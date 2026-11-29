//! Files only this user can reach, which Windows keeps in a file's owner and DACL rather than in
//! mode bits. What fleet makes private gets a protected DACL granting this user and SYSTEM full
//! control, which what is created inside inherits; what fleet reads as private is checked on the
//! open handle, so the answer is about the bytes read, not a path swapped after the check.
//!
//! `windows-permissions` has had no release since 2021. Its wrappers are thin and sound for the
//! few calls used here, and they panic on a DACL entry they cannot decode, which [`not_private`]
//! catches and reads as not private.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

use windows_permissions::constants::{AceType, SeObjectType, SecurityInformation};
use windows_permissions::wrappers::{ConvertSidToStringSid, GetSecurityInfo, SetSecurityInfo};
use windows_permissions::{LocalBox, SecurityDescriptor, Sid};

use crate::identity::{ADMINISTRATORS, SYSTEM, me};

/// Needed to open a directory at all.
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
/// Opens a symlink or junction itself instead of what it points to.
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
/// The access a DACL is read and set with, and the file's type read.
const READ_CONTROL: u32 = 0x0002_0000;
const WRITE_DAC: u32 = 0x0004_0000;
const FILE_READ_ATTRIBUTES: u32 = 0x0080;
/// Who may own a private file besides this user: SYSTEM, and the Administrators, who own what
/// an elevated process of this user creates. Either can take any file anyway.
const OWNERS: [&str; 2] = [SYSTEM, ADMINISTRATORS];
/// Who an entry of a private file's DACL may grant access besides this user: the owners above,
/// CREATOR OWNER, which only stands for whoever creates a file inside, and OWNER RIGHTS, the
/// owner's.
const GRANTEES: [&str; 4] = [SYSTEM, ADMINISTRATORS, "S-1-3-0", "S-1-3-4"];

/// Opens `path` without following a symlink or junction there, refusing one: as `O_NOFOLLOW`
/// does, the check is on the handle, so a link swapped in between cannot be followed.
pub fn open_nofollow(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    let file = options
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    if file.metadata()?.file_type().is_symlink() {
        return Err(io::Error::other(format!(
            "{}: is a symlink or junction",
            path.display()
        )));
    }
    Ok(file)
}

/// Gives `path` a protected DACL: full control for this user and SYSTEM, and nothing for anyone
/// else, the parent's entries no longer inherited. A directory's entries are inherited by what
/// is created in it. The DACL is set on a handle opened without following a link, so a junction
/// swapped in at `path` is refused rather than having its target restricted.
pub fn restrict(path: &Path) -> io::Result<()> {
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
        format!("D:P(A;{inherit};FA;;;{SYSTEM})(A;{inherit};FA;;;{me})").parse()?;
    let dacl = sd
        .dacl()
        .ok_or_else(|| io::Error::other("the private DACL did not parse"))?;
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

/// Creates directory `dir`, its parent existing, private to this user ([`restrict`]).
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir(dir)?;
    restrict(dir)
}

/// Why `path`, a directory, is not private to this user, or `None` when it is: a real directory,
/// not a link to one, that [`not_private`] passes.
pub fn dir_not_private(path: &Path) -> io::Result<Option<String>> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let kind = dir.metadata()?.file_type();
    if kind.is_symlink() || !kind.is_dir() {
        return Ok(Some("is not a directory".to_owned()));
    }
    not_private(&dir)
}

/// Why the open `file` is not private to this user, or `None` when it is: owned by this user,
/// SYSTEM or the Administrators, with a DACL that grants no one else any access. No DACL at all
/// grants everyone everything. Deny entries only take access away, and are passed over.
pub fn not_private(file: &File) -> io::Result<Option<String>> {
    let me = me()?;
    let sd = GetSecurityInfo(
        file,
        SeObjectType::SE_FILE_OBJECT,
        SecurityInformation::Owner | SecurityInformation::Dacl,
    )?;
    // The wrappers panic on what they cannot decode, such as an entry of a type they do not
    // know; that is a DACL this cannot vouch for.
    let verdict = std::panic::catch_unwind(|| judge(&sd, me));
    verdict.unwrap_or_else(|_| Ok(Some("has a DACL that cannot be read".to_owned())))
}

/// Why the object open as `file`, a file or a pipe, is not owned by this user, SYSTEM or the
/// Administrators, or `None` when it is.
pub fn owner_not_mine(file: &File) -> io::Result<Option<String>> {
    let me = me()?;
    let sd = GetSecurityInfo(
        file,
        SeObjectType::SE_FILE_OBJECT,
        SecurityInformation::Owner,
    )?;
    std::panic::catch_unwind(|| owner_problem(&sd, me))
        .unwrap_or_else(|_| Ok(Some("has an owner that cannot be read".to_owned())))
}

fn owner_problem(sd: &SecurityDescriptor, me: &str) -> io::Result<Option<String>> {
    let owner = match sd.owner() {
        Some(sid) => sid_string(sid)?,
        None => return Ok(Some("has no owner".to_owned())),
    };
    Ok((owner != me && !OWNERS.contains(&owner.as_str()))
        .then(|| format!("is owned by {owner}, not this user")))
}

fn judge(sd: &SecurityDescriptor, me: &str) -> io::Result<Option<String>> {
    if let Some(why) = owner_problem(sd, me)? {
        return Ok(Some(why));
    }
    let Some(dacl) = sd.dacl() else {
        return Ok(Some("has no DACL, which grants everyone access".to_owned()));
    };
    for i in 0..dacl.len() {
        let Some(ace) = dacl.get_ace(i) else {
            return Ok(Some("has an entry that cannot be read".to_owned()));
        };
        let grants = !matches!(
            ace.ace_type(),
            AceType::ACCESS_DENIED_ACE_TYPE
                | AceType::ACCESS_DENIED_CALLBACK_ACE_TYPE
                | AceType::ACCESS_DENIED_CALLBACK_OBJECT_ACE_TYPE
                | AceType::ACCESS_DENIED_OBJECT_ACE_TYPE
                | AceType::SYSTEM_AUDIT_ACE_TYPE
                | AceType::SYSTEM_AUDIT_CALLBACK_ACE_TYPE
                | AceType::SYSTEM_AUDIT_CALLBACK_OBJECT_ACE_TYPE
                | AceType::SYSTEM_AUDIT_OBJECT_ACE_TYPE
                | AceType::SYSTEM_MANDATORY_LABEL_ACE_TYPE
                | AceType::SYSTEM_RESOURCE_ATTRIBUTE_ACE_TYPE
                | AceType::SYSTEM_SCOPED_POLICY_ID_ACE_TYPE
        );
        if !grants {
            continue;
        }
        let Some(sid) = ace.sid() else {
            return Ok(Some("has an entry that names no one".to_owned()));
        };
        let sid = sid_string(sid)?;
        if sid != me && !GRANTEES.contains(&sid.as_str()) {
            return Ok(Some(format!("grants {sid} access")));
        }
    }
    Ok(None)
}

fn sid_string(sid: &Sid) -> io::Result<String> {
    ConvertSidToStringSid(sid)?
        .into_string()
        .map_err(|_| io::Error::other("a SID is not UTF-16 text"))
}

#[cfg(test)]
mod tests {
    use windows_permissions::wrappers::SetNamedSecurityInfo;

    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fleet-win-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_private_dir_and_what_is_made_in_it_are_private() {
        let dir = temp("private");
        create_private_dir(&dir).unwrap();
        assert_eq!(dir_not_private(&dir).unwrap(), None);
        let file = dir.join("leases.json");
        std::fs::write(&file, "{}").unwrap();
        assert_eq!(not_private(&File::open(&file).unwrap()).unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_dir_others_may_use_is_not_private() {
        let dir = temp("shared");
        create_private_dir(&dir).unwrap();
        // Authenticated Users, as a directory made in the root of a drive gets them.
        let me = me().unwrap();
        let sd: LocalBox<SecurityDescriptor> =
            format!("D:P(A;OICI;FA;;;{me})(A;OICI;0x1301bf;;;S-1-5-11)")
                .parse()
                .unwrap();
        SetNamedSecurityInfo(
            dir.as_os_str(),
            SeObjectType::SE_FILE_OBJECT,
            SecurityInformation::Dacl | SecurityInformation::ProtectedDacl,
            None,
            None,
            sd.dacl(),
            None,
        )
        .unwrap();
        let why = dir_not_private(&dir).unwrap().unwrap();
        assert!(why.contains("S-1-5-11"), "{why}");
        restrict(&dir).unwrap();
        assert_eq!(dir_not_private(&dir).unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_is_restricted_without_inheritance_flags() {
        let dir = temp("key");
        std::fs::create_dir(&dir).unwrap();
        let key = dir.join("hub.key");
        std::fs::write(&key, "secret").unwrap();
        restrict(&key).unwrap();
        assert_eq!(not_private(&File::open(&key).unwrap()).unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_link_is_not_followed() {
        let dir = temp("link");
        create_private_dir(&dir).unwrap();
        let target = dir.join("target");
        std::fs::write(&target, "keep").unwrap();
        let link = dir.join("link");
        // Creating a symlink needs developer mode or a privilege; without it there is nothing
        // to test.
        if std::os::windows::fs::symlink_file(&target, &link).is_ok() {
            assert!(open_nofollow(OpenOptions::new().read(true), &link).is_err());
        }
        assert!(open_nofollow(OpenOptions::new().read(true), &target).is_ok());
        assert_eq!(
            dir_not_private(&target).unwrap().as_deref(),
            Some("is not a directory")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_junction_is_neither_restricted_nor_taken_for_a_private_dir() {
        let dir = temp("junction");
        create_private_dir(&dir).unwrap();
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
        assert!(restrict(&link).is_err());
        assert_eq!(
            dir_not_private(&link).unwrap().as_deref(),
            Some("is not a directory")
        );
        assert!(open_nofollow(OpenOptions::new().read(true), &link).is_err());
        std::fs::remove_dir(&link).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
