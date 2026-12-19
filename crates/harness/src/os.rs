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

/// Whether anyone but its owner may write to `path`, read as for [`owned_by_me`]: its group or
/// every user on Unix; on Windows anyone but this user, SYSTEM and the Administrators ([`acl`]).
pub fn others_may_write(path: &Path, meta: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = path;
        meta.mode() & 0o022 != 0
    }
    #[cfg(windows)]
    {
        let _ = meta;
        !acl::closed_to_others(path)
    }
}

/// Why the directory `path` is not private to this user, or `None` when it is: on Windows, where
/// what is made in a folder takes its entries, any entry letting anyone but this user, SYSTEM and
/// the Administrators reach it at all is a reason, and so is one that cannot be read
/// (`fleet_win::acl::dir_not_private`).
#[cfg(windows)]
pub fn not_private_dir(path: &Path) -> Option<String> {
    fleet_win::acl::dir_not_private(path).unwrap_or_else(|error| Some(error.to_string()))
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
/// [`set_owner_only`]'s DACL, as Unix's mode 0700 would be, and says whether it made `path`
/// itself. A folder that was there already is left as it is. `windows-permissions` wraps no
/// `CreateDirectoryW` that takes a security descriptor, so each folder gets its DACL right after
/// it is made, before the next is made inside it: until then it has its parent's inherited
/// entries.
#[cfg(windows)]
pub fn create_private_dir_all(path: &Path) -> io::Result<bool> {
    let mut missing = Vec::new();
    let mut at = path;
    loop {
        match std::fs::symlink_metadata(at) {
            Ok(_) => break,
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
    let mut made = false;
    for dir in missing.into_iter().rev() {
        made = match std::fs::create_dir(dir) {
            Ok(()) => {
                set_owner_only(dir)?;
                true
            }
            // Another process made it meanwhile: there already, as far as this call goes.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(error),
        };
    }
    Ok(made)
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
    use std::fs::OpenOptions;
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

    pub(super) fn owned_by_me(path: &Path) -> bool {
        holds(path, owner_is_mine)
    }

    pub(super) fn closed_to_others(path: &Path) -> bool {
        holds(path, closed)
    }

    /// Whether `check` holds of `path`'s owner and DACL; not when they cannot be read. The
    /// wrappers panic on what they cannot decode, such as an entry of a type they do not know, and
    /// that counts as not holding too; catching it needs every profile to keep `panic = "unwind"`.
    fn holds(path: &Path, check: fn(&SecurityDescriptor, &str) -> io::Result<bool>) -> bool {
        let (Ok(sd), Ok(me)) = (descriptor(path), me()) else {
            return false;
        };
        matches!(std::panic::catch_unwind(|| check(&sd, me)), Ok(Ok(true)))
    }

    /// `path`'s owner and DACL, read through a handle that does not follow a symlink or junction,
    /// refusing one: the answer is about what was opened, not a path swapped after a check.
    fn descriptor(path: &Path) -> io::Result<LocalBox<SecurityDescriptor>> {
        let file = OpenOptions::new()
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        if file.metadata()?.file_type().is_symlink() {
            return Err(io::Error::other(format!(
                "{}: is a symlink or junction",
                path.display()
            )));
        }
        GetSecurityInfo(
            &file,
            SeObjectType::SE_FILE_OBJECT,
            SecurityInformation::Owner | SecurityInformation::Dacl,
        )
    }

    fn owner_is_mine(sd: &SecurityDescriptor, me: &str) -> io::Result<bool> {
        let Some(owner) = sd.owner() else {
            return Ok(false);
        };
        let owner = sid_string(owner)?;
        Ok(owner == me || OWNERS.contains(&owner.as_str()))
    }

    fn closed(sd: &SecurityDescriptor, me: &str) -> io::Result<bool> {
        // The wrapper panics on a NULL DACL, which its SDDL names.
        if sd
            .as_sddl()?
            .to_string_lossy()
            .contains("NO_ACCESS_CONTROL")
        {
            return Ok(false);
        }
        let Some(dacl) = sd.dacl() else {
            return Ok(false);
        };
        for i in 0..dacl.len() {
            let Some(ace) = dacl.get_ace(i) else {
                return Ok(false);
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
                _ => return Ok(false),
            }
            if ace.mask().bits() & !READ == 0 {
                continue;
            }
            let Some(sid) = ace.sid() else {
                return Ok(false);
            };
            let sid = sid_string(sid)?;
            if sid != me && !WRITERS.contains(&sid.as_str()) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn sid_string(sid: &Sid) -> io::Result<String> {
        ConvertSidToStringSid(sid)?
            .into_string()
            .map_err(|_| io::Error::other("a SID is not UTF-16 text"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn sd(sddl: &str) -> LocalBox<SecurityDescriptor> {
            sddl.parse().unwrap()
        }

        fn judged(check: fn(&SecurityDescriptor, &str) -> io::Result<bool>, sddl: &str) -> bool {
            let sd = sd(sddl);
            let me = me().unwrap();
            matches!(std::panic::catch_unwind(|| check(&sd, me)), Ok(Ok(true)))
        }

        #[test]
        fn an_owner_is_this_user_system_or_the_administrators() {
            let me = me().unwrap();
            assert!(judged(owner_is_mine, &format!("O:{me}")));
            assert!(judged(owner_is_mine, "O:SY"));
            assert!(judged(owner_is_mine, "O:BA"));
            // BUILTIN\Users, which every user is in.
            assert!(!judged(owner_is_mine, "O:BU"));
            assert!(!judged(owner_is_mine, "D:P(A;;FA;;;SY)"));
        }

        #[test]
        fn a_dacl_is_closed_when_only_this_user_system_and_the_administrators_write() {
            let me = me().unwrap();
            let profile = format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{me})");
            assert!(judged(closed, &profile));
            // Reading, as the Users of a folder under C:\ may, is no write; nor is any read right.
            assert!(judged(closed, &format!("{profile}(A;OICI;0x1200a9;;;BU)")));
            for right in ["FR", "FX", "GR", "GX", "0x1", "0x100000"] {
                let sddl = format!("{profile}(A;;{right};;;BU)");
                assert!(judged(closed, &sddl), "{sddl}");
            }
            // CREATOR OWNER, inherited only by what is made inside.
            assert!(judged(closed, &format!("{profile}(A;OICIIO;GA;;;CO)")));
        }

        #[test]
        fn a_dacl_that_lets_anyone_else_write_is_open() {
            let me = me().unwrap();
            let mine = format!("D:P(A;OICI;FA;;;{me})");
            // Everyone, Authenticated Users' Modify, the adding of folders C:\ gives them, and a
            // single right each: adding a file (`DC`, 0x2), appending or adding a folder (`LC`,
            // 0x4), and a bit no right is named for yet.
            assert!(!judged(closed, &format!("{mine}(A;;FA;;;WD)")));
            assert!(!judged(closed, &format!("{mine}(A;OICI;0x1301bf;;;AU)")));
            assert!(!judged(closed, &format!("{mine}(A;;LC;;;AU)")));
            for right in [
                "0x2", "DC", "0x4", "LC", "0x10", "0x40", "0x100", "0x200", "WD", "WO", "SD", "GW",
                "GA",
            ] {
                let sddl = format!("{mine}(A;;{right};;;BU)");
                assert!(!judged(closed, &sddl), "{sddl}");
            }
            // Inherited, and applying only to what is made inside.
            assert!(!judged(closed, &format!("{mine}(A;OICIID;FA;;;BU)")));
            assert!(!judged(closed, &format!("{mine}(A;OICIIO;FA;;;BU)")));
        }

        #[test]
        fn no_dacl_a_null_one_and_a_deny_entry_are_judged_closed_only_when_safe() {
            let me = me().unwrap();
            assert!(!judged(closed, &format!("O:{me}")));
            assert!(!judged(closed, "D:NO_ACCESS_CONTROL"));
            // Judged before the wrapper is asked for it, so nothing panics.
            assert!(!closed(&sd("D:NO_ACCESS_CONTROL"), me).unwrap());
            // A deny entry alone takes away; it does not excuse an allow entry it may cover.
            assert!(judged(closed, &format!("D:P(D;;FA;;;WD)(A;;FA;;;{me})")));
            assert!(!judged(closed, "D:P(D;;FA;;;WD)(A;;FA;;;WD)"));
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
        fn judge(path: &Path) -> (bool, bool, String) {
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
                !super::super::others_may_write(path, &meta),
                sddl,
            )
        }

        #[test]
        fn a_folder_this_user_made_in_the_profile_is_mine_and_closed() {
            let dir = temp("made");
            let (mine, closed, sddl) = judge(&dir);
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
            let (mine, closed, sddl) = judge(&dir);
            assert!(mine && closed, "{sddl}");
            // Everyone may modify.
            set(
                &dir,
                dacl,
                &format!("D:P(A;OICI;FA;;;{me})(A;OICI;0x1301bf;;;WD)"),
            )
            .unwrap();
            let (mine, closed, sddl) = judge(&dir);
            assert!(mine && !closed, "{sddl}");
            let child = dir.join("child");
            std::fs::create_dir(&child).unwrap();
            let (mine, closed, sddl) = judge(&child);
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
                    let (mine, _, sddl) = judge(&dir);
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
            let (mine, closed, sddl) = judge(&dir);
            assert!(mine && closed, "{sddl}");
            for grantee in ["SY", "BA"] {
                assert!(sddl.contains(&format!("(A;OICI;FA;;;{grantee})")), "{sddl}");
            }
            assert!(!sddl.contains(";WD)"), "{sddl}");
            let child = dir.join("child");
            std::fs::create_dir(&child).unwrap();
            std::fs::write(child.join("file"), "x").unwrap();
            for made in [child.clone(), child.join("file")] {
                let (mine, closed, sddl) = judge(&made);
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
            let before = judge(&top).2;
            let leaf = top.join("a").join("b");
            assert!(super::super::create_private_dir_all(&leaf).unwrap());
            for made in [top.join("a"), leaf.clone()] {
                assert_eq!(
                    super::super::not_private_dir(&made),
                    None,
                    "{}",
                    made.display()
                );
            }
            assert_eq!(judge(&top).2, before);
            assert!(!super::super::create_private_dir_all(&leaf).unwrap());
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
            let (mine, closed, sddl) = judge(&target);
            assert!(mine && closed, "{sddl}");
            // As a caller that follows it sees it, too.
            let meta = std::fs::metadata(&link).unwrap();
            assert!(meta.is_dir());
            assert!(!super::super::owned_by_me(&link, &meta));
            assert!(super::super::others_may_write(&link, &meta));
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
