//! Moving a folder to the user's Trash, from where the owner can put it back: macOS's `~/.Trash`,
//! elsewhere on Unix the freedesktop.org Trash, `$XDG_DATA_HOME/Trash` (by default
//! `~/.local/share/Trash`), with the folder under `files/` and where it came from in
//! `info/<name>.trashinfo`, and on Windows the Recycle Bin. Nothing here deletes: a move that cannot
//! be made leaves the folder where it was.

use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use crate::usage::Lookup;

/// How many names are tried: the folder's own, then `<name> 2` and on.
const NAMES: u32 = 1000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trash {
    Mac(PathBuf),
    FreeDesktop(PathBuf),
    /// Windows's, which the shell keeps per volume and Explorer restores from.
    RecycleBin,
}

impl Trash {
    /// This user's Trash on this host: on Unix from `HOME` and `XDG_DATA_HOME`.
    pub fn of_host(env: Lookup) -> Result<Self, String> {
        if cfg!(windows) {
            return Ok(Self::RecycleBin);
        }
        if cfg!(not(unix)) {
            return Err("khemoo knows no Trash on this OS".to_owned());
        }
        let absolute = |key: &str| env(key).filter(|path| Path::new(path).is_absolute());
        let home = absolute("HOME").ok_or("HOME is not an absolute path")?;
        if cfg!(target_os = "macos") {
            return Ok(Self::Mac(Path::new(&home).join(".Trash")));
        }
        // The specification ignores a relative XDG_DATA_HOME, as it does an unset one.
        let data = absolute("XDG_DATA_HOME")
            .map_or_else(|| Path::new(&home).join(".local/share"), PathBuf::from);
        Ok(Self::FreeDesktop(data.join("Trash")))
    }

    /// Whether `path` can be moved into the Trash: its folders made, each the owner's alone, on the
    /// same volume as `path`. [`Trash::take`] checks this again; asking first lets a caller refuse
    /// before it does anything it cannot undo.
    pub fn ready(&self, path: &Path) -> Result<(), String> {
        if *self == Self::RecycleBin {
            return recyclable(path);
        }
        self.prepare(path).map(drop)
    }

    /// Makes the Trash's folders and checks them for `path`: where its entries go, and where their
    /// info files go.
    fn prepare(&self, path: &Path) -> Result<(PathBuf, Option<PathBuf>), String> {
        let failed = |error: io::Error| failure(path, &error);
        let files = match self {
            Self::Mac(dir) => dir.clone(),
            Self::FreeDesktop(dir) => dir.join("files"),
            Self::RecycleBin => unreachable!("the Recycle Bin keeps no folder of ours"),
        };
        make_dirs(&files).map_err(failed)?;
        let info = match self {
            Self::Mac(_) | Self::RecycleBin => None,
            Self::FreeDesktop(dir) => {
                let info = dir.join("info");
                make_dirs(&info).map_err(failed)?;
                Some(info)
            }
        };
        // Whoever could write to the Trash, or point it elsewhere by a symlink, could take what
        // is moved there, an account's sign-in among it.
        let mut held = vec![files.clone()];
        if let Self::FreeDesktop(dir) = self {
            held.push(dir.clone());
        }
        held.extend(info.clone());
        for dir in &held {
            crate::accounts::own_dir(dir)
                .map_err(|why| format!("the Trash: {why}; nothing was moved"))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let here = std::fs::symlink_metadata(path).map_err(failed)?;
            let there = std::fs::metadata(&files).map_err(failed)?;
            if here.dev() != there.dev() {
                return Err(failed(io::ErrorKind::CrossesDevices.into()));
            }
        }
        Ok((files, info))
    }

    /// Moves `path` into the Trash under its own name, or the first of `<name> 2`, `<name> 3` and
    /// on that is free there, and returns where it went, for a line of text. `now` dates a
    /// freedesktop.org entry. The Recycle Bin names its entries itself.
    pub fn take(&self, path: &Path, now: u64) -> Result<String, String> {
        if *self == Self::RecycleBin {
            recyclable(path)?;
            recycle(path)?;
            return Ok("the Recycle Bin".to_owned());
        }
        let base = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("{} has no name to keep in the Trash", path.display()))?;
        let failed = |error: io::Error| failure(path, &error);
        let (files, info) = self.prepare(path)?;
        for n in 1..=NAMES {
            let name = if n == 1 {
                base.to_owned()
            } else {
                format!("{base} {n}")
            };
            let to = files.join(&name);
            // The specification reserves a name by creating its info file first, exclusively.
            let reserved = match &info {
                None => None,
                Some(info) => {
                    let file = info.join(format!("{name}.trashinfo"));
                    match write_info(&file, path, now) {
                        Ok(()) => Some(file),
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                        Err(error) => return Err(failed(error)),
                    }
                }
            };
            match rename_new(path, &to) {
                Ok(()) => return Ok(to.display().to_string()),
                Err(error) => {
                    if let Some(file) = reserved {
                        let _ = std::fs::remove_file(file);
                    }
                    if error.kind() != io::ErrorKind::AlreadyExists {
                        return Err(failed(error));
                    }
                }
            }
        }
        Err(format!(
            "no free name for {base} in the Trash after {NAMES} tries; nothing was moved"
        ))
    }
}

/// Whether `path` is a real folder the Recycle Bin can take: a link to one would recycle the link
/// and leave what it names where it was, and a network share, a mapped drive's included, has no
/// Recycle Bin. Asked before the sign-out, which cannot be undone.
fn recyclable(path: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path).map_err(|error| failure(path, &error))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!(
            "{} is not a folder; nothing was moved",
            path.display()
        ));
    }
    let real = std::fs::canonicalize(path).map_err(|error| failure(path, &error))?;
    if on_network_share(&real) {
        return Err(format!(
            "{} is on a network share ({}), which has no Recycle Bin; nothing was moved",
            path.display(),
            real.display()
        ));
    }
    Ok(())
}

/// Whether a canonical Windows path names a network share: canonicalizing gives a mapped drive's
/// path as its share's, `\\?\UNC\server\share\...`.
fn on_network_share(real: &Path) -> bool {
    real.to_string_lossy()
        .get(..8)
        .is_some_and(|start| start.eq_ignore_ascii_case(r"\\?\UNC\"))
}

/// Recycles `path`, or leaves it where it was and says why: what the Recycle Bin cannot hold, a
/// folder on a network share among it, is never deleted instead.
#[cfg(windows)]
fn recycle(path: &Path) -> Result<(), String> {
    trash::delete(path).map_err(|error| {
        format!(
            "moving {} to the Recycle Bin: {error}; nothing was moved",
            path.display()
        )
    })
}

#[cfg(not(windows))]
fn recycle(path: &Path) -> Result<(), String> {
    Err(format!(
        "{}: this OS has no Recycle Bin; nothing was moved",
        path.display()
    ))
}

/// Why `path` could not be moved to the Trash.
fn failure(path: &Path, error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::CrossesDevices => format!(
            "{} is on another volume than the Trash; nothing was moved",
            path.display()
        ),
        // Some file systems, NFS among them, cannot rename without replacing.
        io::ErrorKind::InvalidInput => format!(
            "the file system cannot move {} to the Trash without risking another entry there; \
nothing was moved",
            path.display()
        ),
        _ => format!("moving {} to the Trash: {error}", path.display()),
    }
}

/// Makes the directory and its missing parents owner-only, as the specification asks of the Trash.
fn make_dirs(path: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// Creates `file`, failing when it exists, with the entry of `path` trashed at `now`.
fn write_info(file: &Path, path: &Path, now: u64) -> io::Result<()> {
    let mut out = crate::os::private(OpenOptions::new().write(true).create_new(true)).open(file)?;
    let written = out.write_all(trash_info(path, now).as_bytes());
    if written.is_err() {
        let _ = std::fs::remove_file(file);
    }
    written
}

/// A `.trashinfo` file's text. The date is UTC, as this reads no time zone; the specification asks
/// for local time, so a Trash viewer may show it shifted by the zone's offset.
fn trash_info(path: &Path, now: u64) -> String {
    let date = crate::supervisor::iso_of(now);
    format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        escape(&path.display().to_string()),
        date.trim_end_matches('Z')
    )
}

/// A path escaped as a URI's path is (RFC 2396), as the specification asks of `Path=`.
fn escape(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-_.~".contains(&byte) {
            escaped.push(char::from(byte));
        } else {
            let _ = write!(escaped, "%{byte:02X}");
        }
    }
    escaped
}

/// Renames `from` to `to` unless `to` exists, in one step: a check before a plain rename would let
/// one made meanwhile be replaced.
fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(io::Error::from)
    }
    #[cfg(not(unix))]
    {
        let _ = (from, to);
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("trash-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A folder at `path` holding one file, `kept`.
    fn folder(path: &Path, kept: &str) {
        std::fs::create_dir_all(path).unwrap();
        std::fs::write(path.join("kept"), kept).unwrap();
    }

    #[test]
    fn the_host_trash_follows_home_and_xdg_data_home() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        let home = env(&[("HOME", "/home/dev-a")]);
        let xdg = env(&[("HOME", "/home/dev-a"), ("XDG_DATA_HOME", "/data")]);
        let relative = env(&[("HOME", "/home/dev-a"), ("XDG_DATA_HOME", "data")]);
        if cfg!(target_os = "macos") {
            assert_eq!(
                Trash::of_host(&xdg).unwrap(),
                Trash::Mac(PathBuf::from("/home/dev-a/.Trash"))
            );
        } else {
            assert_eq!(
                Trash::of_host(&home).unwrap(),
                Trash::FreeDesktop(PathBuf::from("/home/dev-a/.local/share/Trash"))
            );
            assert_eq!(
                Trash::of_host(&xdg).unwrap(),
                Trash::FreeDesktop(PathBuf::from("/data/Trash"))
            );
            assert_eq!(Trash::of_host(&relative), Trash::of_host(&home));
        }
        assert!(Trash::of_host(&env(&[("HOME", "home")])).is_err());
        assert!(Trash::of_host(&env(&[])).is_err());
    }

    #[test]
    fn a_mac_trash_takes_the_folder_under_a_free_name() {
        let root = scratch("mac");
        let trash = Trash::Mac(root.join("home/.Trash"));
        let first = root.join("agents/claude/claude-work");
        folder(&first, "one");
        assert_eq!(
            trash.take(&first, 0).unwrap(),
            root.join("home/.Trash/claude-work").display().to_string()
        );
        assert!(!first.exists());
        folder(&first, "two");
        let second = PathBuf::from(trash.take(&first, 0).unwrap());
        assert_eq!(second, root.join("home/.Trash/claude-work 2"));
        assert_eq!(
            std::fs::read_to_string(root.join("home/.Trash/claude-work/kept")).unwrap(),
            "one"
        );
        assert_eq!(std::fs::read_to_string(second.join("kept")).unwrap(), "two");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_freedesktop_trash_records_where_each_folder_came_from() {
        let root = scratch("xdg");
        let dir = root.join("data/Trash");
        let trash = Trash::FreeDesktop(dir.clone());
        let first = root.join("my agents/codex/codex-work");
        folder(&first, "one");
        let now = crate::supervisor::epoch_of("2026-12-19T08:30:05Z").unwrap();
        assert_eq!(
            trash.take(&first, now).unwrap(),
            dir.join("files/codex-work").display().to_string()
        );
        let info = std::fs::read_to_string(dir.join("info/codex-work.trashinfo")).unwrap();
        assert_eq!(
            info,
            format!(
                "[Trash Info]\nPath={}\nDeletionDate=2026-12-19T08:30:05\n",
                first.display().to_string().replace(' ', "%20")
            )
        );
        for made in [&dir, &dir.join("files"), &dir.join("info")] {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(made).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        // A name reserved by an info file whose folder never arrived is passed over, and so is a
        // folder left without its info file.
        std::fs::write(dir.join("info/codex-work 2.trashinfo"), "").unwrap();
        std::fs::create_dir(dir.join("files/codex-work 3")).unwrap();
        folder(&first, "two");
        assert_eq!(
            trash.take(&first, now).unwrap(),
            dir.join("files/codex-work 4")
        );
        assert!(!dir.join("info/codex-work 3.trashinfo").exists());
        assert!(dir.join("info/codex-work 4.trashinfo").exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("files/codex-work 4/kept")).unwrap(),
            "two"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_failed_move_leaves_the_folder_and_no_info_file() {
        let root = scratch("fail");
        let dir = root.join("Trash");
        let missing = root.join("agents/claude/claude-gone");
        let error = Trash::FreeDesktop(dir.clone())
            .take(&missing, 0)
            .unwrap_err();
        assert!(error.starts_with("moving "), "{error}");
        assert_eq!(std::fs::read_dir(dir.join("info")).unwrap().count(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_trash_others_could_write_to_or_a_symlink_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("open");
        let account = root.join("agents/claude/claude-work");
        folder(&account, "one");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join(".Trash")).unwrap();
        let error = Trash::Mac(root.join(".Trash"))
            .take(&account, 0)
            .unwrap_err();
        assert!(error.contains("is a symlink"), "{error}");
        let xdg = root.join("Trash");
        std::fs::create_dir_all(xdg.join("files")).unwrap();
        std::fs::set_permissions(xdg.join("files"), std::fs::Permissions::from_mode(0o777))
            .unwrap();
        let error = Trash::FreeDesktop(xdg.clone())
            .take(&account, 0)
            .unwrap_err();
        assert!(
            error.contains("writable by its group or every user"),
            "{error}"
        );
        assert_eq!(std::fs::read_dir(xdg.join("info")).unwrap().count(), 0);
        assert!(
            account.join("kept").is_file(),
            "a refused Trash moves nothing"
        );
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_path_is_escaped_as_a_uri() {
        assert_eq!(escape("/a b/c%d/é-_.~"), "/a%20b/c%25d/%C3%A9-_.~");
    }
}

#[cfg(test)]
mod share_tests {
    use super::*;

    #[test]
    fn a_share_is_known_by_its_canonical_path() {
        for share in [r"\\?\UNC\server\share\agents", r"\\?\unc\nas\home"] {
            assert!(on_network_share(Path::new(share)), "{share}");
        }
        for local in [
            r"\\?\C:\Users\dev-a\agents",
            "/home/dev-a/agents",
            r"\\?\UN",
        ] {
            assert!(!on_network_share(Path::new(local)), "{local}");
        }
    }
}

// The real Recycle Bin of the test's user: a folder made for the test is recycled.
#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn windows_moves_a_folder_to_the_recycle_bin_and_refuses_what_is_no_folder() {
        let trash = Trash::of_host(&|_: &str| None).unwrap();
        assert_eq!(trash, Trash::RecycleBin);
        let root = std::env::temp_dir().join(format!("trash-recycle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let folder = root.join("claude-work");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("kept"), "one").unwrap();
        let file = root.join("a-file");
        std::fs::write(&file, "").unwrap();
        assert!(trash.ready(&file).unwrap_err().contains("is not a folder"));
        assert!(trash.take(&file, 0).is_err());
        assert!(file.exists(), "what is refused stays");
        assert!(trash.ready(&root.join("missing")).is_err());
        trash.ready(&folder).unwrap();
        assert_eq!(trash.take(&folder, 0).unwrap(), "the Recycle Bin");
        assert!(!folder.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
