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
/// The frontmatter keys a skill may carry. Any other, such as `allowed-tools`, which grants tools
/// without asking, or `hooks`, which runs commands, is refused, and so is any line YAML could read
/// as more than one of these with its value.
const KEYS: [&str; 2] = ["name", "description"];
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

/// Why `text` is no skill khemoo installs, if it is not: its frontmatter must open the file at its
/// first byte (no BOM) with `---`, and hold only `name: <text>` and `description: <text>` lines,
/// one each and nothing else, so no YAML form (a quoted key, a flow mapping, an indented key, a
/// continuation line or a comment) can carry another key past the check; and its body must hold
/// no dynamic injection, `` !`cmd` `` or a ```` ```! ```` block, which Claude Code runs as it loads
/// the skill.
fn refusal(text: &str) -> Option<String> {
    let Some(rest) = text.strip_prefix("---\n") else {
        return Some("does not open with a --- line at its first byte".to_owned());
    };
    let Some((front, body)) = rest.split_once("\n---\n") else {
        return Some("has no frontmatter closed by a --- line".to_owned());
    };
    let mut seen = Vec::new();
    for line in front.lines() {
        let key = line
            .split_once(": ")
            .filter(|(key, value)| KEYS.contains(key) && !value.trim().is_empty())
            .map(|(key, _)| key);
        match key {
            Some(key) if !seen.contains(&key) => seen.push(key),
            _ => {
                return Some(format!(
                    "has the frontmatter line '{line}': only name: and description: lines are \
allowed"
                ));
            }
        }
    }
    if seen.len() != KEYS.len() {
        return Some("lacks a name: or description: line".to_owned());
    }
    if body.contains("!`")
        || body
            .lines()
            .any(|line| line.trim_start().starts_with("```!"))
    {
        return Some("runs a command as it loads (!` or a ```! block)".to_owned());
    }
    None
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
    let skill = match files.as_slice() {
        [(name, bytes)] if name == "SKILL.md" => bytes,
        _ => {
            return Err(format!(
                "{} must hold SKILL.md and nothing else: nothing was changed",
                source.display()
            ));
        }
    };
    let text = String::from_utf8(skill.clone())
        .map_err(|_| format!("{}/SKILL.md is not UTF-8", source.display()))?;
    if let Some(why) = refusal(&text) {
        return Err(format!(
            "{}/SKILL.md {why}: nothing was changed",
            source.display()
        ));
    }
    let digest = {
        use sha2::{Digest, Sha256};
        Sha256::digest(skill)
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
    fn only_a_name_and_a_description_pass_and_no_command_runs() {
        assert_eq!(refusal(PLAIN), None);
        for (skill, why) in [
            (
                "---\nname: x\nallowed-tools: Bash\ndescription: y\n---\n",
                "allowed-tools",
            ),
            (
                "---\nname: x\n\"allowed-tools\": Bash\ndescription: y\n---\n",
                "allowed-tools",
            ),
            (
                "---\nname: x\n{hooks: {PreToolUse: []}}\ndescription: y\n---\n",
                "hooks",
            ),
            ("\u{feff}---\nname: x\ndescription: y\n---\n", "first byte"),
            ("---\nname: x\n  hooks: y\ndescription: y\n---\n", "hooks"),
            ("---\nname: x\ndescription: y\n  more\n---\n", "more"),
            (
                "---\nname: x\n# a comment\ndescription: y\n---\n",
                "comment",
            ),
            ("---\nname: x\nname: z\ndescription: y\n---\n", "name: z"),
            ("---\nname: x\n---\n", "lacks"),
            ("---\nname: x\ndescription: y\n", "closed"),
            ("name: x\n", "first byte"),
            (
                "---\nname: x\ndescription: y\n---\nsee !`date`\n",
                "runs a command",
            ),
            (
                "---\nname: x\ndescription: y\n---\n```!\ndate\n```\n",
                "runs a command",
            ),
        ] {
            let error = refusal(skill).unwrap_or_default();
            assert!(error.contains(why), "{skill:?}: {error}");
        }
        let root = scratch("hooks", "---\nname: x\nhooks: y\ndescription: z\n---\n");
        let error = install_in(&root.join("home"), &root.join("checkout"), "claude").unwrap_err();
        assert!(error.ends_with("nothing was changed"), "{error}");
        assert!(!root.join("home").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_skill_folder_holding_more_than_skill_md_is_refused() {
        let root = scratch("extra", PLAIN);
        let source = root.join("checkout/skills").join(SKILL);
        std::fs::write(source.join("helper.sh"), "date\n").unwrap();
        let error = install_in(&root.join("home"), &root.join("checkout"), "claude").unwrap_err();
        assert!(
            error.contains("must hold SKILL.md and nothing else"),
            "{error}"
        );
        std::fs::remove_file(source.join("helper.sh")).unwrap();
        std::fs::create_dir(source.join("scripts")).unwrap();
        assert!(install_in(&root.join("home"), &root.join("checkout"), "claude").is_err());
        assert!(!root.join("home").exists());
        std::fs::remove_dir_all(&root).unwrap();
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
