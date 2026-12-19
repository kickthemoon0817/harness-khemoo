//! What the harness's file handling needs that Unix and Windows give differently: an owner, who
//! else may write, and opens that never follow a symlink or block. Unix keeps the first two in a
//! file's uid and mode; Windows in its owner SID and DACL, which are read through a handle that
//! does not follow a symlink or junction, so there a path that is one counts as neither this
//! user's nor closed to others. Whatever a check cannot read or vouch for counts the same way.

use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::path::Path;

/// Whether this user owns `path`, whose metadata the caller read as `meta`: its effective user on
/// Unix, which answers from `meta`. Windows, whose metadata holds no owner, reads `path` again, and
/// takes SYSTEM and the Administrators for this user too ([`acl`]).
pub fn owned_by_me(path: &Path, meta: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        meta.uid() == rustix::process::geteuid().as_raw()
    }
    #[cfg(windows)]
    {
        let _ = meta;
        acl::owned_by_me(path)
    }
}

/// Whether this user owns the open `file`, read from its handle, so the answer is about what is
/// read through it and not a path swapped since; on Windows SYSTEM and the Administrators count as
/// this user, as for [`owned_by_me`].
pub fn file_owned_by_me(file: &File) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        file.metadata()
            .is_ok_and(|meta| meta.uid() == rustix::process::geteuid().as_raw())
    }
    #[cfg(windows)]
    {
        acl::file_owned_by_me(file)
    }
}

/// Whether its group or every user may write to it. Windows asks [`check`] instead, which reads
/// the owner and DACL together and says why.
#[cfg(unix)]
pub fn others_may_write(meta: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.mode() & 0o022 != 0
}

#[cfg(windows)]
pub use acl::Refused;

/// Whether `path` passes both checks on Windows, read through a handle that does not follow a
/// link: owned by this user, and with a DACL that lets no one else write to it, nor with `reads`
/// read it ([`acl`]). The refusal says why and what would fix it.
#[cfg(windows)]
pub fn check(path: &Path, reads: bool) -> Result<(), Refused> {
    acl::check(path, reads)
}

/// As [`check`] with reads, of the file at `path` opened without following a link; `Ok` when
/// there is none.
#[cfg(windows)]
pub fn check_file(path: &Path) -> Result<(), Refused> {
    let file = match no_follow_nonblocking(OpenOptions::new().read(true)).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Refused::Unreadable(format!("cannot be opened: {error}"))),
    };
    acl::check_file(&file, true)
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

/// Opens owner-only when it creates the file, and never through a symlink: 0600 on Unix; on
/// Windows the file takes its folder's inherited DACL, which [`set_owner_only`] makes this user's.
pub fn private(options: &mut OpenOptions) -> NoFollow<'_> {
    NoFollow(flags(options.mode_private(), Flags::NoFollow))
}

/// As [`private`], and without blocking, so a FIFO planted at the path cannot hang the open.
pub fn private_nonblocking(options: &mut OpenOptions) -> NoFollow<'_> {
    NoFollow(flags(options.mode_private(), Flags::NoFollowNonBlock))
}

/// Opens without blocking, so a FIFO planted at the path cannot hang the open.
pub fn nonblocking(options: &mut OpenOptions) -> &mut OpenOptions {
    flags(options, Flags::NonBlock)
}

/// Opens never through a symlink and without blocking.
pub fn no_follow_nonblocking(options: &mut OpenOptions) -> NoFollow<'_> {
    NoFollow(flags(options, Flags::NoFollowNonBlock))
}

/// An open that refuses a symlink or junction at the path. `O_NOFOLLOW` fails such an open on
/// Unix; Windows' flag opens the link itself instead, which [`NoFollow::open`] then refuses.
pub struct NoFollow<'a>(&'a mut OpenOptions);

impl NoFollow<'_> {
    pub fn open(self, path: impl AsRef<Path>) -> io::Result<File> {
        let file = self.0.open(path.as_ref())?;
        #[cfg(windows)]
        if file.metadata()?.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{}: is a symlink or junction", path.as_ref().display()),
            ));
        }
        Ok(file)
    }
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
    // A symlink or junction at the path is opened as itself, never followed: a junction, being a
    // directory, then fails to open as a file, and a file symlink is opened as the link, not its
    // target, for `NoFollow::open` to refuse. No open blocks here: a named pipe lives only under \\.\pipe\, and its open fails at
    // once when no instance is free.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        match flags {
            Flags::NoFollow | Flags::NoFollowNonBlock => {
                options.custom_flags(acl::FILE_FLAG_OPEN_REPARSE_POINT)
            }
            Flags::NonBlock => options,
        }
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

/// Makes the path owner-only: 0700 for a directory, 0600 for a file. On Windows it gets a
/// protected DACL granting this user, SYSTEM and the Administrators full control, the three the
/// checks accept, and no one else anything, which what is created in a directory inherits; a
/// symlink or junction there is refused, not followed.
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
    #[cfg(windows)]
    {
        acl::restrict(path)
    }
}

/// Creates `path` and its missing parents from the top down, each folder it makes given
/// [`set_owner_only`]'s DACL, as Unix's mode 0700 would be. A folder that was there already is
/// left as it is. `windows-permissions` wraps no `CreateDirectoryW` that takes a security
/// descriptor, so each folder gets its DACL right after it is made, before the next is made
/// inside it: until then it has its parent's inherited entries. Hence nothing is made under a
/// folder that is not this user's or that others may write to, the nearest one there already
/// and one another process made meanwhile alike, since another user could reach into the new
/// folder through it in that window.
#[cfg(windows)]
pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    let refuse = |dir: &Path, top: &Path, refused: Refused| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            not_made_under(dir, top, path, &refused),
        )
    };
    let mut missing = Vec::new();
    let mut at = path;
    loop {
        match std::fs::symlink_metadata(at) {
            Ok(_) if missing.is_empty() => return Ok(()),
            Ok(_) => {
                let top = missing.last().copied().unwrap_or(path);
                check(at, false).map_err(|refused| refuse(at, top, refused))?;
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(at);
                match at.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => at = parent,
                    _ => break,
                }
            }
            Err(error) => return Err(error),
        }
    }
    let order: Vec<&Path> = missing.into_iter().rev().collect();
    for (i, &dir) in order.iter().enumerate() {
        match std::fs::create_dir(dir) {
            Ok(()) => set_owner_only(dir)?,
            // Another process made it meanwhile: there already, as far as this call goes.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let top = order.get(i + 1).copied().unwrap_or(dir);
                check(dir, false).map_err(|refused| refuse(dir, top, refused))?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Why nothing of `path` is made under `dir`, a folder the harness did not make, such as `C:\`.
/// It names no command that would change `dir`, whose entries other programs rely on. Its fix is
/// `top`, the first folder `path` needs inside `dir`, made by hand and restricted so that all
/// below it inherits that, for the harness to make the rest privately inside: restricting only
/// `path` would leave the folders between open to another user, who could rename one and put a
/// folder of their own in its place.
#[cfg(windows)]
fn not_made_under(dir: &Path, top: &Path, path: &Path, refused: &Refused) -> String {
    let top = top.display();
    format!(
        "{} {}, so {} is not made under it: choose a folder under %USERPROFILE% instead, or make \
{top} by hand, give it and all below it only this user, SYSTEM and the Administrators with icacls \
\"{top}\" /inheritance:r /grant:r \"%USERNAME%:(OI)(CI)F\" \"SYSTEM:(OI)(CI)F\" \
\"Administrators:(OI)(CI)F\", and run this again to make the rest inside it",
        dir.display(),
        refused.reason(),
        path.display()
    )
}

/// The owner and DACL of a file or folder on Windows.
///
/// Its owner is this user's when it is this user, or SYSTEM or the Administrators: either can take
/// any file anyway, and an elevated process of this user makes what it creates the
/// Administrators'.
///
/// It is closed to others when its DACL grants no one but this user, SYSTEM and the Administrators
/// any right outside reading it ([`READ`]), so a folder in this user's profile, whose
/// entries name only those three, passes. CREATOR OWNER and OWNER RIGHTS may too: the one stands
/// for whoever creates something inside, the other for the owner. Every entry counts, inherited
/// or set on the file itself, and so does one that applies only to what is created inside. A deny
/// entry is passed over, taking nothing away from an allow entry, so a file is never judged more
/// closed than it is. No DACL, or a NULL one, grants everyone everything, and an entry that
/// is not an allow or deny entry, or names no one, is not understood: each is refused.
#[cfg(windows)]
mod acl {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::Path;

    use fleet_win::identity::{ADMINISTRATORS, SYSTEM, me};
    use windows_permissions::constants::{AceType, SeObjectType, SecurityInformation};
    use windows_permissions::wrappers::{ConvertSidToStringSid, GetSecurityInfo, SetSecurityInfo};
    use windows_permissions::{LocalBox, SecurityDescriptor, Sid};

    /// Opens a symlink or junction itself instead of what it points to.
    pub(super) const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    /// Needed to open a directory at all.
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const READ_CONTROL: u32 = 0x0002_0000;
    const WRITE_DAC: u32 = 0x0004_0000;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;

    /// The rights that only read a file or folder: its data or entries (`0x1`), its extended
    /// attributes (`0x8`), executing it or passing through it (`0x20`), its attributes (`0x80`),
    /// `READ_CONTROL`, `SYNCHRONIZE`, `GENERIC_READ` and `GENERIC_EXECUTE`. Any other bit, one
    /// Windows may give a meaning later included, counts as a write.
    const READ: u32 =
        0x0001 | 0x0008 | 0x0020 | 0x0080 | 0x0002_0000 | 0x0010_0000 | 0x2000_0000 | 0x8000_0000;
    const OWNERS: [&str; 2] = [SYSTEM, ADMINISTRATORS];
    /// SYSTEM, the Administrators, CREATOR OWNER and OWNER RIGHTS.
    const WRITERS: [&str; 4] = [SYSTEM, ADMINISTRATORS, "S-1-3-0", "S-1-3-4"];

    /// Gives `path` its owner-only DACL ([`super::set_owner_only`]), set on a handle opened
    /// without following a link, so a junction swapped in at `path` is refused rather than having
    /// its target restricted. `fleet_win::acl::restrict` grants SYSTEM alone besides this user, as
    /// fleet's own files keep it.
    pub(super) fn restrict(path: &Path) -> io::Result<()> {
        let mut file = OpenOptions::new()
            .access_mode(READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        let kind = file.metadata()?.file_type();
        if kind.is_symlink() {
            return Err(io::Error::other(format!(
                "{}: is a symlink or junction",
                path.display()
            )));
        }
        let inherit = if kind.is_dir() { "OICI" } else { "" };
        let me = me()?;
        let sd: LocalBox<SecurityDescriptor> =
            format!("D:P(A;{inherit};FA;;;SY)(A;{inherit};FA;;;BA)(A;{inherit};FA;;;{me})")
                .parse()?;
        let dacl = sd
            .dacl()
            .ok_or_else(|| io::Error::other("the owner-only DACL did not parse"))?;
        SetSecurityInfo(
            &mut file,
            SeObjectType::SE_FILE_OBJECT,
            SecurityInformation::Dacl | SecurityInformation::ProtectedDacl,
            None,
            None,
            Some(dacl),
            None,
        )
    }

    /// Why a file or folder fails a check on Windows.
    #[derive(Debug, PartialEq, Eq)]
    pub enum Refused {
        /// Its owner and DACL cannot be read or vouched for, as said.
        Unreadable(String),
        /// It is owned by this SID.
        Owner(String),
        /// Its DACL lets `who` write to it, or with `write` false only read it.
        Grants { who: String, write: bool },
    }

    impl Refused {
        /// What is wrong, as a phrase following the path.
        pub fn reason(&self) -> String {
            match self {
                Self::Unreadable(why) => why.clone(),
                Self::Owner(sid) => format!("is owned by {sid}, not this user"),
                Self::Grants { who, write: true } => format!("lets {who} write to it"),
                Self::Grants { who, write: false } => format!("lets {who} read it"),
            }
        }

        /// The refusal of the folder `path`, with what would fix it.
        pub fn message(&self, path: &Path) -> String {
            let reason = self.reason();
            let path = path.display();
            match self {
                Self::Unreadable(_) => format!("{path} {reason}"),
                Self::Owner(_) => format!(
                    "{path} {reason}: remove it and let the harness make it again, or take it \
with: takeown /f \"{path}\""
                ),
                Self::Grants { who, .. } => format!(
                    "{path} {reason}: keep only this user, SYSTEM and the Administrators with \
icacls \"{path}\" /inheritance:r /grant:r \"%USERNAME%:(OI)(CI)F\" \"SYSTEM:(OI)(CI)F\" \
\"Administrators:(OI)(CI)F\", and drop any entry of its own for {who} with icacls \"{path}\" \
/remove \"*{who}\""
                ),
            }
        }
    }

    /// Who a missing or NULL DACL lets in.
    const EVERYONE: &str = "S-1-1-0";

    /// `path`'s owner and its DACL's grants of writes, and of reads too with `reads`, judged as
    /// [`super::acl`] says, through a handle that does not follow a link.
    pub(super) fn check(path: &Path, reads: bool) -> Result<(), Refused> {
        let sd = descriptor(&open(path)?)?;
        guarded(|| judge(&sd, me_or_refused()?, reads))
    }

    /// As [`check`], of a file already open with `READ_CONTROL`.
    pub(super) fn check_file(file: &File, reads: bool) -> Result<(), Refused> {
        let sd = descriptor(file)?;
        guarded(|| judge(&sd, me_or_refused()?, reads))
    }

    pub(super) fn owned_by_me(path: &Path) -> bool {
        open(path).is_ok_and(|file| file_owned_by_me(&file))
    }

    pub(super) fn file_owned_by_me(file: &File) -> bool {
        descriptor(file)
            .and_then(|sd| guarded(|| owner(&sd, me_or_refused()?)))
            .is_ok()
    }

    /// The wrappers panic on what they cannot decode, such as an entry of a type they do not
    /// know, which refuses too; catching it needs every profile to keep `panic = "unwind"`.
    fn guarded(
        check: impl FnOnce() -> Result<(), Refused> + std::panic::UnwindSafe,
    ) -> Result<(), Refused> {
        std::panic::catch_unwind(check).unwrap_or_else(|_| {
            Err(Refused::Unreadable(
                "has a DACL entry that cannot be read".to_owned(),
            ))
        })
    }

    fn me_or_refused() -> Result<&'static str, Refused> {
        me().map_err(|error| Refused::Unreadable(format!("cannot be checked: {error}")))
    }

    /// `path` opened to read its owner and DACL, without following a symlink or junction and
    /// refusing one: the answer is about what was opened, not a path swapped after a check.
    fn open(path: &Path) -> Result<File, Refused> {
        let file = OpenOptions::new()
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .map_err(|error| unreadable(&error))?;
        match file.metadata() {
            Ok(meta) if meta.file_type().is_symlink() => Err(Refused::Unreadable(
                "is a symlink or junction, which is refused on Windows".to_owned(),
            )),
            Ok(_) => Ok(file),
            Err(error) => Err(unreadable(&error)),
        }
    }

    fn descriptor(file: &File) -> Result<LocalBox<SecurityDescriptor>, Refused> {
        GetSecurityInfo(
            file,
            SeObjectType::SE_FILE_OBJECT,
            SecurityInformation::Owner | SecurityInformation::Dacl,
        )
        .map_err(|error| unreadable(&error))
    }

    fn unreadable(error: &io::Error) -> Refused {
        const ERROR_NOT_SUPPORTED: i32 = 50;
        Refused::Unreadable(if error.raw_os_error() == Some(ERROR_NOT_SUPPORTED) {
            "is on a volume with no ACLs (FAT or exFAT), where nothing keeps other users out: keep \
it on an NTFS volume"
                .to_owned()
        } else {
            format!("cannot have its owner and DACL read: {error}")
        })
    }

    fn judge(sd: &SecurityDescriptor, me: &str, reads: bool) -> Result<(), Refused> {
        owner(sd, me)?;
        dacl(sd, me, reads)
    }

    fn owner(sd: &SecurityDescriptor, me: &str) -> Result<(), Refused> {
        let Some(owner) = sd.owner() else {
            return Err(Refused::Unreadable("has no owner".to_owned()));
        };
        let owner = sid_string(owner)?;
        if owner == me || OWNERS.contains(&owner.as_str()) {
            Ok(())
        } else {
            Err(Refused::Owner(owner))
        }
    }

    /// Refuses a grant of a write, the first one found, or with `reads` of a read when no write is
    /// granted.
    fn dacl(sd: &SecurityDescriptor, me: &str, reads: bool) -> Result<(), Refused> {
        let everyone = Refused::Grants {
            who: EVERYONE.to_owned(),
            write: true,
        };
        // The wrapper panics on a NULL DACL, which its SDDL names.
        let sddl = sd.as_sddl().map_err(|error| unreadable(&error))?;
        if sddl.to_string_lossy().contains("NO_ACCESS_CONTROL") {
            return Err(everyone);
        }
        let Some(dacl) = sd.dacl() else {
            return Err(everyone);
        };
        let mut read = None;
        for i in 0..dacl.len() {
            let Some(ace) = dacl.get_ace(i) else {
                return Err(Refused::Unreadable(
                    "has a DACL entry that cannot be read".to_owned(),
                ));
            };
            match ace.ace_type() {
                AceType::ACCESS_ALLOWED_ACE_TYPE
                | AceType::ACCESS_ALLOWED_CALLBACK_ACE_TYPE
                | AceType::ACCESS_ALLOWED_OBJECT_ACE_TYPE
                | AceType::ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE => {}
                AceType::ACCESS_DENIED_ACE_TYPE
                | AceType::ACCESS_DENIED_CALLBACK_ACE_TYPE
                | AceType::ACCESS_DENIED_OBJECT_ACE_TYPE
                | AceType::ACCESS_DENIED_CALLBACK_OBJECT_ACE_TYPE => continue,
                other => {
                    return Err(Refused::Unreadable(format!(
                        "has a DACL entry of type {other:?}, which is not understood"
                    )));
                }
            }
            let Some(sid) = ace.sid() else {
                return Err(Refused::Unreadable(
                    "has a DACL entry that names no one".to_owned(),
                ));
            };
            let sid = sid_string(sid)?;
            if sid == me || WRITERS.contains(&sid.as_str()) {
                continue;
            }
            let mask = ace.mask().bits();
            if mask & !READ != 0 {
                return Err(Refused::Grants {
                    who: sid,
                    write: true,
                });
            }
            if mask != 0 && read.is_none() {
                read = Some(sid);
            }
        }
        match read {
            Some(who) if reads => Err(Refused::Grants { who, write: false }),
            _ => Ok(()),
        }
    }

    fn sid_string(sid: &Sid) -> Result<String, Refused> {
        ConvertSidToStringSid(sid)
            .map_err(|error| unreadable(&error))?
            .into_string()
            .map_err(|_| Refused::Unreadable("has a SID that is not UTF-16 text".to_owned()))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn sd(sddl: &str) -> LocalBox<SecurityDescriptor> {
            sddl.parse().unwrap()
        }

        fn mine(sddl: &str) -> Result<(), Refused> {
            guarded(|| owner(&sd(sddl), me().unwrap()))
        }

        fn closed(sddl: &str) -> bool {
            guarded(|| dacl(&sd(sddl), me().unwrap(), false)).is_ok()
        }

        #[test]
        fn an_owner_is_this_user_system_or_the_administrators() {
            let me = me().unwrap();
            assert_eq!(mine(&format!("O:{me}")), Ok(()));
            assert_eq!(mine("O:SY"), Ok(()));
            assert_eq!(mine("O:BA"), Ok(()));
            // BUILTIN\Users, which every user is in.
            assert_eq!(mine("O:BU"), Err(Refused::Owner("S-1-5-32-545".to_owned())));
            assert!(matches!(
                mine("D:P(A;;FA;;;SY)"),
                Err(Refused::Unreadable(_))
            ));
        }

        #[test]
        fn a_dacl_is_closed_when_only_this_user_system_and_the_administrators_write() {
            let me = me().unwrap();
            let profile = format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{me})");
            assert!(closed(&profile));
            // Reading, as the Users of a folder under C:\ may, is no write; nor is any read right.
            assert!(closed(&format!("{profile}(A;OICI;0x1200a9;;;BU)")));
            for right in ["FR", "FX", "GR", "GX", "0x1", "0x100000"] {
                let sddl = format!("{profile}(A;;{right};;;BU)");
                assert!(closed(&sddl), "{sddl}");
            }
            // CREATOR OWNER, inherited only by what is made inside.
            assert!(closed(&format!("{profile}(A;OICIIO;GA;;;CO)")));
        }

        #[test]
        fn a_dacl_that_lets_anyone_else_write_is_open() {
            let me = me().unwrap();
            let mine = format!("D:P(A;OICI;FA;;;{me})");
            // Everyone, Authenticated Users' Modify, the adding of folders C:\ gives them, and a
            // single right each: adding a file (`DC`, 0x2), appending or adding a folder (`LC`,
            // 0x4), and a bit no right is named for yet.
            assert!(!closed(&format!("{mine}(A;;FA;;;WD)")));
            assert!(!closed(&format!("{mine}(A;OICI;0x1301bf;;;AU)")));
            assert!(!closed(&format!("{mine}(A;;LC;;;AU)")));
            for right in [
                "0x2", "DC", "0x4", "LC", "0x10", "0x40", "0x100", "0x200", "WD", "WO", "SD", "GW",
                "GA",
            ] {
                let sddl = format!("{mine}(A;;{right};;;BU)");
                assert!(!closed(&sddl), "{sddl}");
            }
            // Inherited, and applying only to what is made inside.
            assert!(!closed(&format!("{mine}(A;OICIID;FA;;;BU)")));
            assert!(!closed(&format!("{mine}(A;OICIIO;FA;;;BU)")));
        }

        #[test]
        fn no_dacl_a_null_one_and_a_deny_entry_are_judged_closed_only_when_safe() {
            let me = me().unwrap();
            assert!(!closed(&format!("O:{me}")));
            // Judged before the wrapper is asked for it, so nothing panics.
            let everyone = Err(Refused::Grants {
                who: EVERYONE.to_owned(),
                write: true,
            });
            assert_eq!(dacl(&sd("D:NO_ACCESS_CONTROL"), me, false), everyone);
            // A deny entry alone takes away; it does not excuse an allow entry it may cover.
            assert!(closed(&format!("D:P(D;;FA;;;WD)(A;;FA;;;{me})")));
            assert!(!closed("D:P(D;;FA;;;WD)(A;;FA;;;WD)"));
        }

        #[test]
        fn a_read_is_refused_only_when_asked_and_a_write_before_it() {
            let me = me().unwrap();
            let read = format!("O:{me}D:P(A;OICI;FA;;;{me})(A;OICI;FR;;;BU)");
            assert_eq!(guarded(|| judge(&sd(&read), me, false)), Ok(()));
            assert_eq!(
                guarded(|| judge(&sd(&read), me, true)),
                Err(Refused::Grants {
                    who: "S-1-5-32-545".to_owned(),
                    write: false
                })
            );
            let both = format!("{read}(A;OICI;0x1301bf;;;AU)");
            assert_eq!(
                guarded(|| judge(&sd(&both), me, true)),
                Err(Refused::Grants {
                    who: "S-1-5-11".to_owned(),
                    write: true
                })
            );
        }

        #[test]
        fn a_refused_drive_root_is_named_in_no_command() {
            for refused in [
                Refused::Grants {
                    who: "S-1-5-11".to_owned(),
                    write: true,
                },
                Refused::Owner("S-1-5-80-956008885".to_owned()),
            ] {
                let message = super::super::not_made_under(
                    Path::new(r"C:\"),
                    Path::new(r"C:\agents"),
                    Path::new(r"C:\agents\state"),
                    &refused,
                );
                for command in [
                    r#"icacls "C:\""#,
                    r#"icacls "C:\agents\state""#,
                    "takeown",
                    "/remove",
                ] {
                    assert!(!message.contains(command), "{message}");
                }
                assert!(
                    message.contains(r#"icacls "C:\agents" /inheritance:r"#),
                    "{message}"
                );
                assert!(message.contains("(OI)(CI)F"), "{message}");
                assert!(message.contains("%USERPROFILE%"), "{message}");
            }
        }

        #[test]
        fn a_refusal_names_its_fix() {
            let path = Path::new(r"C:\agents");
            let open = Refused::Grants {
                who: "S-1-5-11".to_owned(),
                write: true,
            }
            .message(path);
            assert!(
                open.contains(r#"icacls "C:\agents" /inheritance:r"#),
                "{open}"
            );
            assert!(open.contains(r#"/remove "*S-1-5-11""#), "{open}");
            let fat = unreadable(&io::Error::from_raw_os_error(50)).message(path);
            assert!(fat.contains("no ACLs (FAT or exFAT)"), "{fat}");
            let owner = Refused::Owner("S-1-5-21-1".to_owned()).message(path);
            assert!(owner.contains(r#"takeown /f "C:\agents""#), "{owner}");
        }

        fn temp(name: &str) -> std::path::PathBuf {
            let dir =
                std::env::temp_dir().join(format!("harness-acl-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir(&dir).unwrap();
            dir
        }

        fn set(path: &Path, what: SecurityInformation, sddl: &str) -> io::Result<()> {
            let sd = sd(sddl);
            windows_permissions::wrappers::SetNamedSecurityInfo(
                path.as_os_str(),
                SeObjectType::SE_FILE_OBJECT,
                what,
                sd.owner(),
                None,
                sd.dacl(),
                None,
            )
        }

        /// Whether `path` is this user's and closed to others, as a caller that does not follow
        /// a link asks, with its SDDL to say why on a runner whose folders differ.
        fn look(path: &Path) -> (bool, bool, String) {
            let meta = std::fs::symlink_metadata(path).unwrap();
            let sddl = windows_permissions::wrappers::GetNamedSecurityInfo(
                path.as_os_str(),
                SeObjectType::SE_FILE_OBJECT,
                SecurityInformation::Owner | SecurityInformation::Dacl,
            )
            .and_then(|sd| sd.as_sddl())
            .map_or_else(
                |error| error.to_string(),
                |sddl| sddl.to_string_lossy().into(),
            );
            (
                super::super::owned_by_me(path, &meta),
                open(path)
                    .and_then(|file| descriptor(&file))
                    .and_then(|sd| guarded(|| dacl(&sd, me().unwrap(), false)))
                    .is_ok(),
                sddl,
            )
        }

        #[test]
        fn a_folder_this_user_made_in_the_profile_is_mine_and_closed() {
            let dir = temp("made");
            let (mine, closed, sddl) = look(&dir);
            assert!(mine && closed, "{sddl}");
            std::fs::remove_dir(&dir).unwrap();
        }

        #[test]
        fn a_folder_everyone_may_write_to_is_open_and_so_is_what_inherits_that() {
            let dir = temp("everyone");
            let me = me().unwrap();
            let dacl = SecurityInformation::Dacl | SecurityInformation::ProtectedDacl;
            // Everyone may read and execute: no write.
            set(
                &dir,
                dacl,
                &format!("D:P(A;OICI;FA;;;{me})(A;OICI;0x1200a9;;;WD)"),
            )
            .unwrap();
            let (mine, closed, sddl) = look(&dir);
            assert!(mine && closed, "{sddl}");
            // Everyone may modify.
            set(
                &dir,
                dacl,
                &format!("D:P(A;OICI;FA;;;{me})(A;OICI;0x1301bf;;;WD)"),
            )
            .unwrap();
            let (mine, closed, sddl) = look(&dir);
            assert!(mine && !closed, "{sddl}");
            let child = dir.join("child");
            std::fs::create_dir(&child).unwrap();
            let (mine, closed, sddl) = look(&child);
            assert!(mine && !closed, "inherited: {sddl}");
            std::fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_folder_another_user_owns_is_not_mine() {
            let dir = temp("owner");
            // Naming an owner other than this user or a group it may own for takes
            // SeRestorePrivilege enabled, which a test run does not have; the SDDL test above
            // covers the judgement then.
            match set(&dir, SecurityInformation::Owner, "O:BU") {
                Ok(()) => {
                    let (mine, _, sddl) = look(&dir);
                    assert!(!mine, "{sddl}");
                }
                Err(error) => {
                    eprintln!("skipped: cannot give the folder to BUILTIN\\Users: {error}");
                }
            }
            std::fs::remove_dir(&dir).unwrap();
        }

        #[test]
        fn a_folder_made_owner_only_is_mine_and_closed_and_so_is_what_is_made_in_it() {
            let dir = temp("private");
            let me = me().unwrap();
            // Open to everyone first, so what closes it is set_owner_only, not the profile's DACL.
            set(
                &dir,
                SecurityInformation::Dacl | SecurityInformation::ProtectedDacl,
                &format!("D:P(A;OICI;FA;;;{me})(A;OICI;FA;;;WD)"),
            )
            .unwrap();
            super::super::set_owner_only(&dir).unwrap();
            let (mine, closed, sddl) = look(&dir);
            assert!(mine && closed, "{sddl}");
            for grantee in ["SY", "BA"] {
                assert!(sddl.contains(&format!("(A;OICI;FA;;;{grantee})")), "{sddl}");
            }
            assert!(!sddl.contains(";WD)"), "{sddl}");
            let child = dir.join("child");
            std::fs::create_dir(&child).unwrap();
            std::fs::write(child.join("file"), "x").unwrap();
            for made in [child.clone(), child.join("file")] {
                let (mine, closed, sddl) = look(&made);
                assert!(mine && closed, "{}: {sddl}", made.display());
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn each_missing_folder_is_made_private_and_one_already_there_is_left() {
            let top = temp("all");
            let me = me().unwrap();
            set(
                &top,
                SecurityInformation::Dacl | SecurityInformation::ProtectedDacl,
                &format!("D:P(A;OICI;FA;;;{me})(A;OICI;0x1200a9;;;WD)"),
            )
            .unwrap();
            let before = look(&top).2;
            let leaf = top.join("a").join("b");
            super::super::create_private_dir_all(&leaf).unwrap();
            for made in [top.join("a"), leaf.clone()] {
                assert_eq!(check(&made, true), Ok(()), "{}", made.display());
            }
            assert_eq!(look(&top).2, before);
            super::super::create_private_dir_all(&leaf).unwrap();
            std::fs::remove_dir_all(&top).unwrap();
        }

        #[test]
        fn nothing_is_made_under_a_folder_others_may_write_to() {
            let top = temp("open-top");
            let me = me().unwrap();
            set(
                &top,
                SecurityInformation::Dacl | SecurityInformation::ProtectedDacl,
                &format!("D:P(A;OICI;FA;;;{me})(A;OICI;0x1301bf;;;WD)"),
            )
            .unwrap();
            let refused = super::super::create_private_dir_all(&top.join("a").join("b"))
                .unwrap_err()
                .to_string();
            assert!(refused.contains("lets S-1-1-0 write to it"), "{refused}");
            assert!(!top.join("a").exists());
            // Its command acts on the first folder it would make, not on the folder it refused,
            // which is not the harness's, nor on the last, which would leave the first open.
            for (dir, named) in [
                (top.clone(), false),
                (top.join("a"), true),
                (top.join("a").join("b"), false),
            ] {
                let quoted = format!("icacls \"{}\"", dir.display());
                assert_eq!(refused.contains(&quoted), named, "{quoted}: {refused}");
            }
            assert!(
                !refused.contains("takeown") && !refused.contains("/remove"),
                "{refused}"
            );
            assert!(refused.contains("%USERPROFILE%"), "{refused}");
            // One there already is the caller's to judge.
            super::super::create_private_dir_all(&top).unwrap();
            std::fs::remove_dir_all(&top).unwrap();
        }

        #[test]
        fn a_no_follow_open_refuses_a_link_and_never_reaches_its_target() {
            use super::super::{no_follow_nonblocking, private};
            let dir = temp("open");
            let target = dir.join("target");
            std::fs::create_dir(&target).unwrap();
            let junction = dir.join("junction");
            let made = std::process::Command::new("cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(&junction)
                .arg(&target)
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
            let create = || private(OpenOptions::new().write(true).create(true)).open(&junction);
            assert!(create().is_err());
            assert!(
                no_follow_nonblocking(OpenOptions::new().read(true))
                    .open(&junction)
                    .is_err()
            );
            assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
            let file = dir.join("file");
            std::fs::write(&file, "keep").unwrap();
            let link = dir.join("link");
            // A file symlink takes developer mode or a privilege; without it, a junction is all
            // a test can plant.
            match std::os::windows::fs::symlink_file(&file, &link) {
                Ok(()) => {
                    assert!(
                        private(OpenOptions::new().write(true).truncate(true))
                            .open(&link)
                            .is_err()
                    );
                    assert!(
                        no_follow_nonblocking(OpenOptions::new().read(true))
                            .open(&link)
                            .is_err()
                    );
                    assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep");
                }
                Err(error) => eprintln!("skipped the file symlink: {error}"),
            }
            assert!(
                private(OpenOptions::new().write(true).create(true))
                    .open(dir.join("plain"))
                    .is_ok()
            );
            std::fs::remove_dir(&junction).unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_junction_is_neither_mine_nor_closed() {
            let dir = temp("junction");
            let target = dir.join("target");
            std::fs::create_dir(&target).unwrap();
            let link = dir.join("link");
            // A junction needs no privilege, unlike a symlink.
            let made = std::process::Command::new("cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(&link)
                .arg(&target)
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
            let (mine, closed, sddl) = look(&target);
            assert!(mine && closed, "{sddl}");
            // As a caller that follows it sees it, too.
            let meta = std::fs::metadata(&link).unwrap();
            assert!(meta.is_dir());
            assert!(!super::super::owned_by_me(&link, &meta));
            assert!(check(&link, false).is_err());
            assert!(super::super::set_owner_only(&link).is_err());
            std::fs::remove_dir(&link).unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
        }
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
