//! `khemoo install-skill <agent>`: links this checkout's `skills/khemoo-accounts` into the agent's
//! own skills folder, so the agent learns when and how to use `khemoo accounts run` and `open`. A
//! link, not a copy, so the skill follows the checkout as it is updated.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

const SKILL: &str = "khemoo-accounts";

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
    let source = checkout.join("skills").join(SKILL);
    if !source.join("SKILL.md").is_file() {
        return Err(format!("{} holds no SKILL.md", source.display()));
    }
    let link = home.join(".claude").join("skills").join(SKILL);
    match std::fs::symlink_metadata(&link) {
        Ok(meta)
            if meta.file_type().is_symlink()
                && std::fs::read_link(&link).ok() == Some(source.clone()) =>
        {
            return Ok(format!(
                "{} already links to {}; nothing was changed",
                link.display(),
                source.display()
            ));
        }
        Ok(_) => {
            return Err(format!(
                "{} is there already and is not this checkout's skill: nothing was changed; move \
it away first to link {}",
                link.display(),
                source.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("{}: {error}", link.display())),
    }
    if let Some(parent) = link.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    symlink(&source, &link).map_err(|error| format!("{}: {error}", link.display()))?;
    Ok(format!(
        "linked {} to {}: Claude Code loads the skill in its next session",
        link.display(),
        source.display()
    ))
}

#[cfg(unix)]
fn symlink(source: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(source, link)
}

/// Windows lets only an administrator, or a user with Developer Mode on, make a symlink.
#[cfg(windows)]
fn symlink(source: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(source, link).map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!("{error}; a symlink needs Developer Mode on, or an administrator's shell"),
        )
    })
}

// What is refused, which makes no link: it runs on every OS.
#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("skill-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("checkout/skills").join(SKILL)).unwrap();
        std::fs::write(
            dir.join("checkout/skills").join(SKILL).join("SKILL.md"),
            "---\n",
        )
        .unwrap();
        dir
    }

    #[test]
    fn something_else_at_the_path_is_left_as_it_is() {
        let root = scratch("taken");
        let link = root.join("home/.claude/skills").join(SKILL);
        std::fs::create_dir_all(&link).unwrap();
        std::fs::write(link.join("SKILL.md"), "the owner's own").unwrap();
        let error = install_in(&root.join("home"), &root.join("checkout"), "claude").unwrap_err();
        assert!(error.contains("is there already"), "{error}");
        assert_eq!(
            std::fs::read_to_string(link.join("SKILL.md")).unwrap(),
            "the owner's own"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_claude_is_supported_and_codex_not_yet() {
        let root = scratch("agents");
        let home = root.join("home");
        let error = install_in(&home, &root.join("checkout"), "codex").unwrap_err();
        assert!(error.starts_with("not yet"), "{error}");
        assert!(install_in(&home, &root.join("checkout"), "agy").is_err());
        let error = install_in(&home, &root.join("elsewhere"), "claude").unwrap_err();
        assert!(error.contains("holds no SKILL.md"), "{error}");
        assert!(!home.exists(), "nothing was made");
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;

    #[test]
    fn the_skill_is_linked_once_and_again_is_left_alone() {
        let root = std::env::temp_dir().join(format!("skill-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let source = root.join("checkout/skills").join(SKILL);
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("SKILL.md"), "---\n").unwrap();
        let home = root.join("home");
        let done = install_in(&home, &root.join("checkout"), "claude").unwrap();
        assert!(done.starts_with("linked "), "{done}");
        let link = home.join(".claude/skills").join(SKILL);
        assert_eq!(std::fs::read_link(&link).unwrap(), source);
        let again = install_in(&home, &root.join("checkout"), "claude").unwrap();
        assert!(again.contains("already links"), "{again}");
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(root.join("other"), &link).unwrap();
        let error = install_in(&home, &root.join("checkout"), "claude").unwrap_err();
        assert!(error.contains("is there already"), "{error}");
        assert_eq!(std::fs::read_link(&link).unwrap(), root.join("other"));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
