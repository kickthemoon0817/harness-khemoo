//! `khemoo install-skill <agent>`: writes the khemoo-accounts skill this build carries into the
//! agent's own skills folder, so the agent learns when and how to use `khemoo accounts run` and
//! `open`. The skill is compiled in from `skills/khemoo-accounts/SKILL.md` and never read from the
//! checkout at run time: what a session loads is what this build shipped and was reviewed with,
//! not whatever a checkout or a branch holds later. A marker beside it names the build it came
//! from and marks the folder as khemoo's to replace.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::dashboard::files;

const SKILL: &str = "khemoo-accounts";
/// The skill, as this build carries it.
const SKILL_MD: &str = include_str!("../../../../skills/khemoo-accounts/SKILL.md");
/// The file that marks a skill folder as one khemoo wrote, naming the build it came from.
const MARKER: &str = ".khemoo-skill";

pub(super) fn install(agent: &str) -> ExitCode {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    let done = match home {
        None => Err("neither HOME nor USERPROFILE is set".to_owned()),
        Some(home) => install_in(&home, agent),
    };
    match done {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("khemoo install-skill: {why}");
            ExitCode::FAILURE
        }
    }
}

/// The version line a marker holds for this build's skill.
fn version() -> String {
    use sha2::{Digest, Sha256};
    let digest =
        Sha256::digest(SKILL_MD.as_bytes())
            .iter()
            .take(6)
            .fold(String::new(), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            });
    format!("khemoo {} skill {digest}", env!("CARGO_PKG_VERSION"))
}

fn install_in(home: &Path, agent: &str) -> Result<String, String> {
    match agent {
        "claude" => {}
        "codex" => {
            return Err(
                "not yet: Codex's skill folder is not supported yet; only claude is".to_owned(),
            );
        }
        _ => return Err(format!("'{agent}': only claude is supported")),
    }
    let folder = home.join(".claude").join("skills").join(SKILL);
    let skill = folder.join("SKILL.md");
    let marker = folder.join(MARKER);
    let foreign = || {
        format!(
            "{} is there already and khemoo did not write it: nothing was changed; move it away \
first",
            folder.display()
        )
    };
    let before = match std::fs::symlink_metadata(&folder) {
        Ok(meta) if meta.is_dir() => {
            let ours = [&skill, &marker]
                .iter()
                .all(|path| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()));
            if !ours {
                return Err(foreign());
            }
            let before = files::read_owned_text(&marker, 4096)
                .map_err(|_| foreign())?
                .lines()
                .next()
                .unwrap_or_default()
                .to_owned();
            let same = files::read_owned_text(&skill, SKILL_MD.len() as u64 + 1)
                .is_ok_and(|text| text == SKILL_MD);
            if same && before == version() {
                return Ok(format!("{} is up to date: {before}", skill.display()));
            }
            Some(before)
        }
        Ok(_) => return Err(foreign()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("{}: {error}", folder.display())),
    };
    if before.is_none() {
        super::make_private_dir(&folder, true)
            .map_err(|error| format!("{}: {error}", folder.display()))?;
    }
    let write = |path: &Path, text: &str| {
        files::write_replacing(path, text).map_err(|error| format!("{}: {error}", path.display()))
    };
    write(&skill, SKILL_MD)?;
    let now = version();
    write(&marker, &format!("{now}\n"))?;
    Ok(match before {
        Some(before) => format!(
            "updated {} from {before} to {now}: Claude Code loads it in its next session",
            skill.display()
        ),
        None => format!(
            "installed {} as {now}: Claude Code loads it in its next session",
            skill.display()
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The repository's own skill, checked as it is built in: a name and a description and no
    /// other frontmatter, and nothing Claude Code would run as it loads the skill, nor a
    /// placeholder that could build such a thing.
    #[test]
    fn the_skill_built_in_has_only_a_name_a_description_and_no_command() {
        // Checked out with CRLF, the skill would be written so on Windows alone: .gitattributes
        // keeps it LF.
        assert!(!SKILL_MD.contains('\r'), "a CR in the skill");
        let rest = SKILL_MD.strip_prefix("---\n").expect("frontmatter first");
        let (front, body) = rest.split_once("\n---\n").expect("frontmatter closed");
        let keys: Vec<&str> = front
            .lines()
            .map(|line| line.split_once(": ").map_or(line, |(key, _)| key))
            .collect();
        assert_eq!(keys, ["name", "description"]);
        assert!(!body.trim().is_empty());
        for marker in ["!`", "```!", "$ARGUMENTS"] {
            assert!(!SKILL_MD.contains(marker), "{marker}");
        }
        let bytes = SKILL_MD.as_bytes();
        assert!(
            !bytes
                .windows(2)
                .any(|pair| pair[0] == b'$' && (pair[1].is_ascii_digit() || pair[1] == b'{')),
            "a $ placeholder"
        );
    }

    fn home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("skill-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_skill_is_written_then_up_to_date_then_updated() {
        let home = home("write");
        let done = install_in(&home, "claude").unwrap();
        assert!(done.starts_with("installed "), "{done}");
        let skill = home.join(".claude/skills").join(SKILL).join("SKILL.md");
        assert_eq!(std::fs::read_to_string(&skill).unwrap(), SKILL_MD);
        let marker = std::fs::read_to_string(skill.with_file_name(MARKER)).unwrap();
        assert_eq!(marker, format!("{}\n", version()));
        let again = install_in(&home, "claude").unwrap();
        assert!(again.contains("is up to date"), "{again}");
        std::fs::write(&skill, "changed by hand\n").unwrap();
        let updated = install_in(&home, "claude").unwrap();
        assert!(updated.starts_with("updated "), "{updated}");
        assert_eq!(std::fs::read_to_string(&skill).unwrap(), SKILL_MD);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_folder_khemoo_did_not_write_is_left_as_it_is() {
        let home = home("taken");
        let folder = home.join(".claude/skills").join(SKILL);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("SKILL.md"), "the owner's own").unwrap();
        let error = install_in(&home, "claude").unwrap_err();
        assert!(error.contains("khemoo did not write it"), "{error}");
        assert_eq!(
            std::fs::read_to_string(folder.join("SKILL.md")).unwrap(),
            "the owner's own"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn only_claude_is_supported_and_codex_not_yet() {
        let home = home("agents");
        let error = install_in(&home, "codex").unwrap_err();
        assert!(error.starts_with("not yet"), "{error}");
        assert!(install_in(&home, "agy").is_err());
        assert!(!home.join(".claude").exists(), "nothing was made");
        std::fs::remove_dir_all(&home).unwrap();
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;

    #[test]
    fn a_link_at_the_target_is_refused() {
        let home = std::env::temp_dir().join(format!("skill-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let elsewhere = home.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::create_dir_all(home.join(".claude/skills")).unwrap();
        let folder = home.join(".claude/skills").join(SKILL);
        std::os::unix::fs::symlink(&elsewhere, &folder).unwrap();
        assert!(install_in(&home, "claude").is_err());
        std::fs::remove_file(&folder).unwrap();
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join(MARKER), "khemoo 0 skill 0\n").unwrap();
        std::os::unix::fs::symlink(elsewhere.join("x"), folder.join("SKILL.md")).unwrap();
        let error = install_in(&home, "claude").unwrap_err();
        assert!(error.contains("khemoo did not write it"), "{error}");
        assert!(
            !elsewhere.join("x").exists(),
            "nothing was written through the link"
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn the_skill_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("skill-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        install_in(&home, "claude").unwrap();
        let folder = home.join(".claude/skills").join(SKILL);
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&folder), 0o700);
        assert_eq!(mode(&folder.join("SKILL.md")), 0o600);
        std::fs::remove_dir_all(&home).unwrap();
    }
}
