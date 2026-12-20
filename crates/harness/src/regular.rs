//! Opening a file that must be a regular one: a config or state file that another process could
//! swap for a symlink, a FIFO or a device.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// Opens `path` for reading only when it is a regular file. A symlink is refused rather than
/// followed, and the open never blocks: a FIFO would otherwise hang the reader until a writer came.
pub fn open(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        #[allow(clippy::cast_possible_wrap)]
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags.bits() as i32)
            .open(path)?
    };
    // Windows opens a symlink's target, and has no FIFO a path names, so the link is refused by
    // its own metadata first.
    #[cfg(not(unix))]
    let file = {
        if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "a symlink"));
        }
        File::open(path)?
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// A regular file's text, opened as [`open`] opens it, invalid UTF-8 replaced; refused past
/// `limit` bytes.
pub fn read_text(path: &Path, limit: u64) -> io::Result<String> {
    let mut bytes = Vec::new();
    open(path)?.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("over {limit} bytes"),
        ));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The last `bytes` of a regular file, opened as [`open`] opens it, from its first whole line;
/// empty when it cannot be read.
pub fn read_tail(path: &Path, bytes: u64) -> String {
    let Ok(mut file) = open(path) else {
        return String::new();
    };
    let Ok(size) = file.seek(SeekFrom::End(0)) else {
        return String::new();
    };
    let start = size.saturating_sub(bytes);
    let mut data = Vec::new();
    if file.seek(SeekFrom::Start(start)).is_err()
        || file.take(bytes).read_to_end(&mut data).is_err()
    {
        return String::new();
    }
    let text = String::from_utf8_lossy(&data).into_owned();
    match text.split_once('\n') {
        Some((_, rest)) if start > 0 => rest.to_owned(),
        _ => text,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn only_a_regular_file_opens() {
        let dir = std::env::temp_dir().join(format!("regular-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("plain");
        std::fs::write(&plain, "x").unwrap();
        std::os::unix::fs::symlink(&plain, dir.join("link")).unwrap();
        let fifo = dir.join("fifo");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        assert!(open(&plain).is_ok());
        assert!(open(&dir.join("link")).is_err());
        assert!(open(&fifo).is_err(), "a FIFO is refused without blocking");
        assert!(open(&dir).is_err());
        assert_eq!(read_text(&plain, 1).unwrap(), "x");
        assert!(read_text(&plain, 0).is_err());
        assert!(read_text(&dir.join("link"), 10).is_err());
        std::fs::write(&plain, "first\nsecond\nthird\n").unwrap();
        assert_eq!(read_tail(&plain, 100), "first\nsecond\nthird\n");
        assert_eq!(
            read_tail(&plain, 10),
            "third\n",
            "from the first whole line"
        );
        assert_eq!(read_tail(&dir.join("link"), 100), "");
        assert_eq!(read_tail(&fifo, 100), "");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
