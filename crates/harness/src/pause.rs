//! `harness pause-edits`: a paused issue's edits, kept as a WIP commit on the issue's own branch.
//! `git stash` is no place for them: every worktree of a repository shares one stash list, so a
//! resumed tick could pop another issue's edits.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};

use crate::home::env_nonempty;

#[derive(clap::Args)]
#[command(after_help = "\
Commits the worktree's changes to tracked files as one WIP commit on its branch, which must be an
issue branch, <BRANCH_PREFIX><issue>-<slug> (BRANCH_PREFIX defaults to ai/), in a worktree under
WORKTREE_ROOT. Untracked files are left out and named, unless --include-untracked adds those git
does not ignore. No hook runs, the commit is not signed and nothing is pushed. With nothing to
commit it commits nothing. Refuses a detached HEAD, another branch, unmerged paths, and a merge,
cherry-pick, revert, rebase or `git am` in progress. A submodule keeps only its recorded commit:
edits inside it are not committed.")]
pub struct Args {
    /// The issue's worktree, or a directory inside it.
    worktree: PathBuf,
    /// Commit untracked files too, except those git ignores.
    #[arg(long)]
    include_untracked: bool,
}

pub fn run(args: &Args) -> ExitCode {
    match pause(&args.worktree, args.include_untracked) {
        Ok(message) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("harness pause-edits: {message}");
            ExitCode::from(1)
        }
    }
}

fn pause(worktree: &Path, include_untracked: bool) -> Result<String, String> {
    let top = git(worktree, &["rev-parse", "--show-toplevel"])
        .map_err(|why| format!("{} is no git worktree: {why}", worktree.display()))?;
    let top = Path::new(&top);
    let root = env_nonempty("WORKTREE_ROOT")
        .ok_or("WORKTREE_ROOT is not set: it names where issue worktrees live")?;
    let inside = Path::new(&root)
        .canonicalize()
        .ok()
        .zip(top.canonicalize().ok())
        .is_some_and(|(root, top)| top != root && top.starts_with(&root));
    if !inside {
        return Err(format!(
            "{} is not under WORKTREE_ROOT ({}): no issue worktree",
            top.display(),
            Path::new(&root).display()
        ));
    }
    let branch = git(top, &["symbolic-ref", "-q", "--short", "HEAD"])
        .map_err(|_| "HEAD is detached: no issue branch to commit on".to_owned())?;
    let prefix = env_nonempty("BRANCH_PREFIX")
        .map_or_else(|| "ai/".to_owned(), |p| p.to_string_lossy().into_owned());
    let issue = issue_of(&branch, &prefix).ok_or_else(|| {
        format!("{branch} is no issue branch ({prefix}<issue>-<slug>): nothing committed")
    })?;
    for head in ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD"] {
        if git(top, &["rev-parse", "-q", "--verify", head]).is_ok() {
            return Err(format!("a {head} is in progress: finish or abort it first"));
        }
    }
    // `git am` and a rebase stopped on a commit keep the branch checked out.
    for (state, what) in [
        ("rebase-merge", "a rebase"),
        ("rebase-apply", "a rebase or `git am`"),
    ] {
        let path = top.join(git(top, &["rev-parse", "--git-path", state])?);
        if path.exists() {
            return Err(format!("{what} is in progress: finish or abort it first"));
        }
    }
    if !git(top, &["ls-files", "--unmerged"])?.is_empty() {
        return Err("the index has unmerged paths: resolve them first".to_owned());
    }
    git(top, &["add", if include_untracked { "-A" } else { "-u" }])?;
    let left = git(top, &["ls-files", "--others", "--exclude-standard"])?;
    let left = if left.is_empty() {
        String::new()
    } else {
        let names: Vec<&str> = left.lines().collect();
        let more = if names.len() > 10 { ", ..." } else { "" };
        format!(
            "; {} untracked file(s) left out, not committed: {}{more}",
            names.len(),
            names[..names.len().min(10)].join(", ")
        )
    };
    if git(top, &["diff", "--cached", "--quiet"]).is_ok() {
        return Ok(format!("nothing to commit on {branch}{left}"));
    }
    // core.hooksPath to an empty place skips every hook, which --no-verify alone does not.
    let message = format!("WIP: paused edits of #{issue}");
    git(
        top,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--no-verify",
            "-m",
            &message,
        ],
    )?;
    let head = git(top, &["rev-parse", "--short", "HEAD"])?;
    Ok(format!("committed {head} on {branch}: {message}{left}"))
}

/// The issue number of `<prefix><issue>-<slug>`.
fn issue_of(branch: &str, prefix: &str) -> Option<u64> {
    let (number, slug) = branch.strip_prefix(prefix)?.split_once('-')?;
    if slug.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    number.parse().ok()
}

/// git's trimmed stdout, or its last stderr line on failure.
fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output: Output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|error| format!("git: {error}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(stderr
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map_or_else(|| format!("git {} failed", args.join(" ")), str::to_owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_issue_of_an_issue_branch_only() {
        assert_eq!(issue_of("ai/42-fix-the-thing", "ai/"), Some(42));
        assert_eq!(issue_of("work/7-x", "work/"), Some(7));
        for other in [
            "main",
            "ai/42",
            "ai/42-",
            "ai/x-42-y",
            "other/42-y",
            "ai/-y",
        ] {
            assert_eq!(issue_of(other, "ai/"), None, "{other}");
        }
    }
}
