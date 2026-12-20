//! `khemoo install-skill <agent>`: copies this checkout's `skills/khemoo-accounts` into the agent's
//! own skills folder, so the agent learns when and how to use `khemoo accounts run` and `open`. A
//! copy, not a link: what a session loads is what was installed and read, not whatever the
//! checkout holds later, as on another branch. A marker in the copy names the khemoo version and
//! the SKILL.md digest it was taken at, and marks the folder as khemoo's to replace.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const SKILL: &str = "khemoo-accounts";
/// The file that marks a skill folder as one khemoo copied.
const MARKER: &str = ".khemoo-skill";
/// Frontmatter keys a skill must not carry: they grant tools without asking, or run commands.
const REFUSED_KEYS: [&str; 2] = ["allowed-tools", "hooks"];
/// The most a skill's file may hold.
const FILE_LIMIT: u64 = 1 << 20;

pub(super) fn install(agent: &str) -> ExitCode {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    let done = match (home, crate::home::harness_home()) {
        (None, _) => Err("neither HOME nor USERPROFILE is set".to_owned()),
        (_, None) => Err(
            "this khemoo is not in a checkout's target folder: set HARNESS_HOME \
to the checkout"
                .to_owned(),
        ),
        (Some(home), Some(checkout)) => install_in(&home, &checkout, agent),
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

/// The frontmatter key of each line between the opening and closing `---`.
fn frontmatter_keys(text: &str) -> Vec<&str> {
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return Vec::new();
    }
    lines
        .take_while(|line| line.trim_end() != "---")
        .filter(|line| !line.starts_with([' ', '\t', '-', '#']))
        .filter_map(|line| line.split_once(':').map(|(key, _)| key.trim()))
        .collect()
}

fn install_in(home: &Path, checkout: &Path, agent: &str) -> Result<String, String> {
    match agent {
        "claude" => {}
        "codex" => {
            return Err(
                "not yet: Codex's skill folder is not supported yet; only claude is".to_owned(),
            );
        }
        _ => return Err(format!("'{agent}': only claude is supported")),
    }
    let source = checkout
        .join("skills")
        .join(SKILL)
        .canonicalize()
        .map_err(|error| format!("{}: {error}", checkout.join("skills").join(SKILL).display()))?;
    let files = files_of(&source)?;
    let skill = files
        .iter()
        .find(|(name, _)| name == "SKILL.md")
        .ok_or_else(|| format!("{} holds no SKILL.md", source.display()))?;
    let text = String::from_utf8(skill.1.clone())
        .map_err(|_| format!("{}/SKILL.md is not UTF-8", source.display()))?;
    if let Some(key) = frontmatter_keys(&text)
        .into_iter()
        .find(|key| REFUSED_KEYS.contains(key))
    {
        return Err(format!(
            "{}/SKILL.md sets {key}, which a skill khemoo installs may not: nothing was changed",
            source.display()
        ));
    }
    let digest = {
        use sha2::{Digest, Sha256};
        Sha256::digest(&skill.1)
            .iter()
            .take(6)
            .fold(String::new(), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            })
    };
    let version = format!("khemoo {} skill {digest}", env!("CARGO_PKG_VERSION"));
    let target = home.join(".claude").join("skills").join(SKILL);
    let before = match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.is_dir() => {
            let marker = std::fs::read_to_string(target.join(MARKER)).map_err(|_| {
                format!(
                    "{} is there already and khemoo did not install it: nothing was changed; \
move it away first",
                    target.display()
                )
            })?;
            let before = marker.lines().next().unwrap_or_default().to_owned();
            if before == version {
                return Ok(format!(
                    "{} is already {version}; nothing was changed",
                    target.display()
                ));
            }
            Some(before)
        }
        Ok(_) => {
            return Err(format!(
                "{} is there already and is not a folder khemoo installed: nothing was changed; \
move it away first",
                target.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("{}: {error}", target.display())),
    };
    let parent = target.parent().unwrap_or(home);
    std::fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
    // Written beside it first, so a copy that fails leaves the installed one as it was.
    let fresh = parent.join(format!(".{SKILL}.new"));
    let _ = std::fs::remove_dir_all(&fresh);
    let written = std::fs::create_dir(&fresh)
        .and_then(|()| {
            files
                .iter()
                .try_for_each(|(name, bytes)| std::fs::write(fresh.join(name), bytes))
        })
        .and_then(|()| {
            std::fs::write(
                fresh.join(MARKER),
                format!("{version}\nfrom {}\n", source.display()),
            )
        });
    if let Err(error) = written {
        let _ = std::fs::remove_dir_all(&fresh);
        return Err(format!("{}: {error}", fresh.display()));
    }
    if before.is_some() {
        std::fs::remove_dir_all(&target)
            .map_err(|error| format!("{}: {error}", target.display()))?;
    }
    std::fs::rename(&fresh, &target).map_err(|error| format!("{}: {error}", target.display()))?;
    Ok(match before {
        Some(before) => format!(
            "updated {} from {before} to {version}, copied from {}: Claude Code loads it in its \
next session",
            target.display(),
            source.display()
        ),
        None => format!(
            "copied {} to {} as {version}: Claude Code loads it in its next session",
            source.display(),
            target.display()
        ),
    })
}

/// The regular files of a skill folder, by name. A folder in it, a link or a file over
/// [`FILE_LIMIT`] is refused: the skill is one flat folder of text.
fn files_of(dir: &Path) -> Result<Vec<(String, Vec<u8>)>, String> {
    let entries = std::fs::read_dir(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("{}: {error}", dir.display()))?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let name = entry.file_name().into_string().ok();
        match name {
            Some(name) if meta.is_file() && meta.len() <= FILE_LIMIT && name != MARKER => {
                let bytes =
                    std::fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
                files.push((name, bytes));
            }
            _ => {
                return Err(format!(
                    "{} is no small regular file: a skill is one folder of text files",
                    path.display()
                ));
            }
        }
    }
    files.sort();
    Ok(files)
}

// What is copied and refused, on every OS.
#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str, skill: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("skill-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("checkout/skills").join(SKILL)).unwrap();
        std::fs::write(
            dir.join("checkout/skills").join(SKILL).join("SKILL.md"),
            skill,
        )
        .unwrap();
        dir
    }

    const PLAIN: &str = "---\nname: khemoo-accounts\ndescription: x\n---\n\nbody\n";

    #[test]
    fn the_skill_is_copied_with_its_version_and_updated_in_place() {
        let root = scratch("copy", PLAIN);
        let home = root.join("home");
        let checkout = root.join("checkout");
        let done = install_in(&home, &checkout, "claude").unwrap();
        assert!(done.starts_with("copied "), "{done}");
        let target = home.join(".claude/skills").join(SKILL);
        assert!(
            !std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(target.join("SKILL.md")).unwrap(),
            PLAIN
        );
        let marker = std::fs::read_to_string(target.join(MARKER)).unwrap();
        assert!(marker.starts_with("khemoo "), "{marker}");
        let source = checkout.join("skills").join(SKILL).canonicalize().unwrap();
        assert!(
            marker.contains(&format!("from {}", source.display())),
            "{marker}"
        );
        let again = install_in(&home, &checkout, "claude").unwrap();
        assert!(again.contains("nothing was changed"), "{again}");
        std::fs::write(source.join("SKILL.md"), format!("{PLAIN}more\n")).unwrap();
        let updated = install_in(&home, &checkout, "claude").unwrap();
        assert!(updated.starts_with("updated "), "{updated}");
        assert!(
            std::fs::read_to_string(target.join("SKILL.md"))
                .unwrap()
                .ends_with("more\n")
        );
        std::fs::write(source.join("SKILL.md"), "changed later\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(target.join("SKILL.md")).unwrap(),
            format!("{PLAIN}more\n"),
            "the copy is pinned: a change in the checkout reaches it only through install-skill"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn something_else_at_the_path_is_left_as_it_is() {
        let root = scratch("taken", PLAIN);
        let target = root.join("home/.claude/skills").join(SKILL);
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("SKILL.md"), "the owner's own").unwrap();
        let error = install_in(&root.join("home"), &root.join("checkout"), "claude").unwrap_err();
        assert!(error.contains("khemoo did not install it"), "{error}");
        assert_eq!(
            std::fs::read_to_string(target.join("SKILL.md")).unwrap(),
            "the owner's own"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_skill_that_grants_tools_or_runs_hooks_is_refused() {
        for skill in [
            "---\nname: x\nallowed-tools: Bash\n---\n",
            "---\nname: x\nhooks:\n  PreToolUse: []\n---\n",
        ] {
            let root = scratch("keys", skill);
            let error =
                install_in(&root.join("home"), &root.join("checkout"), "claude").unwrap_err();
            assert!(
                error.contains("which a skill khemoo installs may not"),
                "{error}"
            );
            assert!(!root.join("home").exists());
            std::fs::remove_dir_all(&root).unwrap();
        }
        assert_eq!(
            frontmatter_keys("---\nname: x\ndescription: says allowed-tools: no\n---\nhooks: x\n"),
            ["name", "description"]
        );
    }

    #[test]
    fn only_claude_is_supported_and_codex_not_yet() {
        let root = scratch("agents", PLAIN);
        let home = root.join("home");
        let error = install_in(&home, &root.join("checkout"), "codex").unwrap_err();
        assert!(error.starts_with("not yet"), "{error}");
        assert!(install_in(&home, &root.join("checkout"), "agy").is_err());
        assert!(install_in(&home, &root.join("elsewhere"), "claude").is_err());
        assert!(!home.exists(), "nothing was made");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
