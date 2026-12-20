//! `harness claimable`: the dependency-aware queue depth. Counts the open `ISSUE_LABEL` issues
//! without a live claimant whose "Depends on:" issue numbers are all closed, and which are not
//! parked for the owner (`SIGNOFF_LABEL`) or the operator (`OPERATOR_LABEL`). Prints one integer, or
//! nothing and exits non-zero when GitHub cannot be read.
//!
//! Priority: an issue labelled `LOW_LABEL` counts only when no other issue of the list is
//! claimable, and none labelled `FIRST_LABEL` is claimable anywhere; an issue labelled `LANE_LABEL`
//! (the model lane; off when empty) without `FIRST_LABEL` counts only while no `FIRST_LABEL` issue is
//! claimable anywhere. So low-priority work and lane work wait for the take-first queue.
//!
//! Anyone can comment on a public repository, so a claim or withdraw line counts only in a comment
//! by the account this `gh` reads as (which must be gh's stored login, the one ticks post as:
//! `bin/tick.sh check` compares them) or by a login `OPERATOR_LOGINS` names, and only as a line of
//! its own in the comment's Harness trace block. The supervisor posts as that account too, but under its own heading and with no HTML, so
//! nothing it is asked to write holds or frees a claim.

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;

use crate::config::Config;
use crate::gh;
use crate::home::{env_nonempty, harness_home};
use crate::operator::Authors;

#[derive(clap::Args)]
#[command(after_help = "\
Reads GH_REPO (required), ISSUE_LABEL, WIP_LABEL, SIGNOFF_LABEL, OPERATOR_LABEL, FIRST_LABEL, LOW_LABEL
and LANE_LABEL, harness.env's OPERATOR_LOGINS, and the local claims under $HARNESS_STATE/locks (else
$HARNESS_HOME/state/locks). With QUEUE_TOTAL_FILE set, it also writes there how many open ISSUE_LABEL
issues it listed, claimed ones included.")]
pub struct Args {}

static TRACE: LazyLock<Regex> = LazyLock::new(|| {
    constant(r"(?is)<details>\s*<summary>\s*Harness trace\s*</summary>(.*?)</details>")
});
static CLAIMED: LazyLock<Regex> = LazyLock::new(|| {
    constant(r"(?m)^[ \t]*harness tick [^\n]*?pid ([0-9]+) (?:claiming|resuming)\b")
});
static WITHDRAWN: LazyLock<Regex> = LazyLock::new(|| {
    constant(r"(?m)^[ \t]*harness tick [^\n]*?pid ([0-9]+) (?:withdrawing|pausing|releasing)\b")
});
static DEPENDS_LINE: LazyLock<Regex> = LazyLock::new(|| constant(r"Depends on[^:\n]*:\s*(.*)"));
static ISSUE_REF: LazyLock<Regex> = LazyLock::new(|| constant(r"#([0-9]+)"));

fn constant(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|error| panic!("{pattern}: {error}"))
}

#[derive(Deserialize)]
struct Issue {
    number: u64,
    #[serde(default)]
    body: Option<String>,
    labels: Vec<Label>,
}

#[derive(Deserialize)]
struct Label {
    name: String,
}

/// An issue comment as `gh issue view --json comments` gives it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comment {
    #[serde(default)]
    body: String,
    /// GitHub gives none for a deleted account.
    #[serde(default)]
    author: Option<Author>,
    /// Whether the token's own account wrote it. Required: a gh that leaves it out would make every
    /// claim look like a stranger's, so the count fails instead.
    viewer_did_author: bool,
}

#[derive(Deserialize)]
struct Author {
    login: String,
}

impl Issue {
    fn has(&self, label: &str) -> bool {
        self.labels.iter().any(|own| own.name == label)
    }
}

struct Queue {
    repo: String,
    issue_label: String,
    wip: String,
    signoff: String,
    operator: String,
    first: String,
    low: String,
    lane: String,
    claim_locks: Option<PathBuf>,
    /// The logins besides the token's own whose claim and withdraw lines count.
    operators: Vec<String>,
    open: HashSet<u64>,
}

pub fn run(_args: &Args) -> ExitCode {
    match count() {
        Ok(count) => {
            println!("{count}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("harness claimable: {message}");
            ExitCode::from(1)
        }
    }
}

/// The setting, or `default` when it is unset or empty, as `${NAME:=default}` reads it.
fn setting(name: &str, default: &str) -> String {
    env_nonempty(name).map_or_else(
        || default.to_owned(),
        |value| value.to_string_lossy().into_owned(),
    )
}

fn count() -> Result<usize, String> {
    let repo = env_nonempty("GH_REPO")
        .ok_or("GH_REPO is not set: name the repository as owner/name")?
        .to_string_lossy()
        .into_owned();
    // A tick takes a local claim (`harness claim`) before its claim comment reaches GitHub.
    let claim_locks = env_nonempty("HARNESS_STATE")
        .map(PathBuf::from)
        .or_else(|| harness_home().map(|home| home.join("state")))
        .map(|state| state.join("locks"));
    let mut queue = Queue {
        repo,
        issue_label: setting("ISSUE_LABEL", "ai"),
        wip: setting("WIP_LABEL", "ai:wip"),
        signoff: setting("SIGNOFF_LABEL", "ai:signoff"),
        operator: setting("OPERATOR_LABEL", "ai:operator"),
        first: setting("FIRST_LABEL", "ai:first"),
        low: setting("LOW_LABEL", "ai:low"),
        lane: setting("LANE_LABEL", ""),
        claim_locks,
        operators: operator_logins(),
        open: HashSet::new(),
    };
    // gh's own message reaches the caller, which logs the last line of what the count printed.
    let listed = gh::run(&queue.list_args(&queue.issue_label), gh::Stderr::Inherit)
        .map_err(|error| format!("gh issue list failed: {error}"))?;
    if !listed.status.success() {
        return Err("gh issue list failed".to_owned());
    }
    let issues: Vec<Issue> = serde_json::from_slice(&listed.stdout)
        .map_err(|error| format!("gh issue list: {error}"))?;
    queue.open = issues.iter().map(|issue| issue.number).collect();
    // The supervisor's queue event weighs the open issues of the queue, claimed ones included, from
    // this same listing: a claim and its label move an issue out of the claimable count, never out
    // of this one.
    if let Some(path) = env_nonempty("QUEUE_TOTAL_FILE") {
        std::fs::write(PathBuf::from(path), format!("{}\n", issues.len()))
            .map_err(|error| format!("QUEUE_TOTAL_FILE: {error}"))?;
    }
    queue.count(&issues)
}

/// `OPERATOR_LOGINS`, a rail, from harness.env alone. Unset or unreadable, it names nobody: the
/// owner, members and collaborators it stands for when unset are not this check's to trust.
fn operator_logins() -> Vec<String> {
    let Ok(config) = Config::load(|key| key == "OPERATOR_LOGINS") else {
        return Vec::new();
    };
    match Authors::from_env(&|key| config.get(key)) {
        Ok(Authors::Logins(logins)) => logins,
        Ok(Authors::Associated) => Vec::new(),
        Err(message) => {
            eprintln!("harness claimable: {message}; only the token's own claims count");
            Vec::new()
        }
    }
}

impl Queue {
    fn list_args<'a>(&'a self, label: &'a str) -> [&'a str; 12] {
        [
            "issue",
            "list",
            "--repo",
            &self.repo,
            "--label",
            label,
            "--state",
            "open",
            "--limit",
            "100",
            "--json",
            "number,body,labels",
        ]
    }

    fn count(&self, issues: &[Issue]) -> Result<usize, String> {
        let mut candidates = Vec::new();
        for issue in issues {
            if self.claimable(issue)? {
                candidates.push(issue);
            }
        }
        // An empty LANE_LABEL names no label, so with the lane off no issue is lane work.
        let lane_work = |issue: &Issue| {
            !self.lane.is_empty() && issue.has(&self.lane) && !issue.has(&self.first)
        };
        let gated = candidates
            .iter()
            .any(|issue| issue.has(&self.low) || lane_work(issue));
        let first_waiting = gated && self.first_waiting(&candidates)?;
        let mut keep = candidates
            .iter()
            .filter(|issue| !(issue.has(&self.low) || (lane_work(issue) && first_waiting)))
            .count();
        if keep == 0 && !first_waiting {
            keep = candidates
                .iter()
                .filter(|issue| issue.has(&self.low))
                .count();
        }
        Ok(keep)
    }

    fn claimable(&self, issue: &Issue) -> Result<bool, String> {
        if self.local_claim_alive(issue.number) {
            return Ok(false);
        }
        // An issue waiting for its sign-off is never claimable, however its claimant ended.
        // Nor is one paused until the operator answers it: a tick could only find it waiting.
        if issue.has(&self.signoff) || issue.has(&self.operator) {
            return Ok(false);
        }
        if issue.has(&self.wip) && self.claimant_alive(issue.number)? {
            return Ok(false);
        }
        // Every "Depends on" line counts: ticks append blockers on new lines.
        let body = issue.body.as_deref().unwrap_or_default();
        for line in DEPENDS_LINE.captures_iter(body) {
            for dependency in ISSUE_REF.captures_iter(&line[1]) {
                // A number too large to be an issue cannot be closed.
                let Ok(number) = dependency[1].parse::<u64>() else {
                    return Ok(false);
                };
                if !self.closed(number)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// What `gh issue view` printed, or nothing when it failed.
    fn view(&self, number: u64, json: &str, jq: &str) -> Result<String, String> {
        let number = number.to_string();
        let output = gh::run(
            &[
                "issue", "view", &number, "--repo", &self.repo, "--json", json, "--jq", jq,
            ],
            gh::Stderr::Discard,
        )
        .map_err(|error| format!("gh issue view: {error}"))?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn closed(&self, number: u64) -> Result<bool, String> {
        if self.open.contains(&number) {
            return Ok(false);
        }
        // A dependency named by a PR number is met once the PR merges (its state reads MERGED).
        Ok(matches!(
            self.view(number, "state", ".state")?.trim(),
            "CLOSED" | "MERGED"
        ))
    }

    fn claimant_alive(&self, number: u64) -> Result<bool, String> {
        let text = self.view(number, "comments", ".comments")?;
        if text.trim().is_empty() {
            return Ok(false);
        }
        let comments: Vec<Comment> = serde_json::from_str(&text)
            .map_err(|error| format!("gh issue view {number} comments: {error}"))?;
        Ok(claim_held(&comments, &self.operators))
    }

    /// The local claim is taken before the comment, so it sees a claimant the comments do not
    /// show yet.
    fn local_claim_alive(&self, number: u64) -> bool {
        let Some(locks) = &self.claim_locks else {
            return false;
        };
        let Ok(file) = File::open(locks.join(format!("claim.{number}"))) else {
            return false;
        };
        let mut bytes = Vec::new();
        if file.take(4096).read_to_end(&mut bytes).is_err() {
            return false;
        }
        String::from_utf8_lossy(&bytes)
            .split_whitespace()
            .nth(1)
            .is_some_and(|pid| alive(pid, true))
    }

    /// Whether a `FIRST_LABEL` issue is claimable, among the candidates or anywhere else.
    fn first_waiting(&self, candidates: &[&Issue]) -> Result<bool, String> {
        if candidates.iter().any(|issue| issue.has(&self.first)) {
            return Ok(true);
        }
        if self.issue_label == self.first {
            return Ok(false);
        }
        let output = gh::run(&self.list_args(&self.first), gh::Stderr::Discard)
            .map_err(|error| format!("gh issue list: {error}"))?;
        if !output.status.success() {
            return Ok(false);
        }
        let others: Vec<Issue> = if output.stdout.is_empty() {
            Vec::new()
        } else {
            serde_json::from_slice(&output.stdout)
                .map_err(|error| format!("gh issue list: {error}"))?
        };
        for issue in others
            .iter()
            .filter(|issue| !self.open.contains(&issue.number))
        {
            if self.claimable(issue)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// The pids `pattern` names on the protocol lines of `body`'s Harness trace blocks. A comment under
/// the supervisor's heading has none: it posts as the tick account, from text anyone can ask for.
fn protocol_pids<'a>(body: &'a str, pattern: &Regex) -> Vec<&'a str> {
    if crate::answer::supervisor_posted(body) {
        return Vec::new();
    }
    TRACE
        .captures_iter(body)
        .filter_map(|block| block.get(1))
        .flat_map(|block| pattern.captures_iter(block.as_str()))
        .filter_map(|caps| caps.get(1).map(|pid| pid.as_str()))
        .collect()
}

/// Whether a comment the token's own account wrote claims `pid`, among `gh issue view`'s comments
/// (`--jq .comments`).
pub(crate) fn own_comment_claims(text: &str, pid: &str) -> Result<bool, String> {
    let comments: Vec<Comment> =
        serde_json::from_str(text).map_err(|error| format!("gh issue view comments: {error}"))?;
    Ok(comments.iter().any(|comment| {
        comment.viewer_did_author && protocol_pids(&comment.body, &CLAIMED).contains(&pid)
    }))
}

/// Held while any pid that claimed and did not later withdraw is a live process of this user;
/// withdrawn or dead claimants make the issue resumable. Only the trusted authors' comments are
/// read: a stranger's claim would hold an orphaned issue forever, and their withdraw would free a
/// live one. Ticks run as the harness's own user, so another user's process is no tick's.
fn claim_held(comments: &[Comment], operators: &[String]) -> bool {
    let trusted: Vec<&str> = comments
        .iter()
        .filter(|comment| {
            comment.viewer_did_author
                || comment.author.as_ref().is_some_and(|author| {
                    operators
                        .iter()
                        .any(|login| login.eq_ignore_ascii_case(&author.login))
                })
        })
        .map(|comment| comment.body.as_str())
        .collect();
    let pids = |pattern: &'static Regex| {
        trusted
            .iter()
            .flat_map(|body| protocol_pids(body, pattern))
            .collect::<Vec<_>>()
    };
    let withdrawn: HashSet<&str> = pids(&WITHDRAWN).into_iter().collect();
    pids(&CLAIMED)
        .into_iter()
        .any(|pid| !withdrawn.contains(pid) && alive(pid, false))
}

/// Whether the process `pid` (decimal digits) exists. Signal 0 tests it without sending one; a
/// process of another user refuses the signal, and counts only when `others` says so.
fn alive(pid: &str, others: bool) -> bool {
    if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    // Pid 1 is init and lives as long as the host: no tick is ever it, so a claim naming it would
    // hold its issue for good.
    if pid.parse::<u64>().is_ok_and(|pid| pid <= 1) {
        return false;
    }
    #[cfg(not(unix))]
    return {
        let _ = others;
        pid.parse().is_ok_and(crate::process::alive)
    };
    #[cfg(unix)]
    alive_unix(pid, others)
}

#[cfg(unix)]
fn alive_unix(pid: &str, others: bool) -> bool {
    let Some(pid) = pid
        .parse::<i32>()
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return false;
    };
    signalled(rustix::process::test_kill_process(pid), others)
}

/// What signal 0's answer says: delivered, a live process of this user; refused (`EPERM`), a live
/// process of another user, which counts only when `others` says so.
#[cfg(unix)]
fn signalled(answer: rustix::io::Result<()>, others: bool) -> bool {
    match answer {
        Ok(()) => true,
        Err(error) => others && error == rustix::io::Errno::PERM,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_is_alive_and_nonsense_is_not() {
        assert!(alive(&std::process::id().to_string(), false));
        for pid in ["", "0", "1", "01", "-1", "abc", "99999999999"] {
            assert!(!alive(pid, true), "{pid}");
        }
    }

    fn comment(login: &str, own: bool, body: &str) -> Comment {
        Comment {
            body: body.to_owned(),
            author: Some(Author {
                login: login.to_owned(),
            }),
            viewer_did_author: own,
        }
    }

    fn trace(line: &str) -> String {
        format!("Noted.\n\n<details><summary>Harness trace</summary>\n\n{line}\n</details>")
    }

    fn claiming(pid: &str) -> String {
        trace(&format!(
            "harness tick 2026-12-01T00:00:00Z pid {pid} claiming, budget 60 min"
        ))
    }

    fn withdrawing(pid: &str) -> String {
        trace(&format!("harness tick pid {pid} withdrawing"))
    }

    fn live() -> String {
        std::process::id().to_string()
    }

    #[test]
    fn the_tokens_own_claim_holds_the_issue() {
        assert!(claim_held(
            &[comment("harness-bot", true, &claiming(&live()))],
            &[]
        ));
    }

    #[test]
    fn a_strangers_claim_is_ignored() {
        assert!(!claim_held(
            &[comment("stranger", false, &claiming(&live()))],
            &[]
        ));
    }

    #[test]
    fn an_operator_logins_claim_counts_whatever_its_case() {
        let operators = ["Owner-A".to_owned()];
        assert!(claim_held(
            &[comment("owner-a", false, &claiming(&live()))],
            &operators
        ));
        assert!(!claim_held(
            &[comment("owner-b", false, &claiming(&live()))],
            &operators
        ));
    }

    #[test]
    fn a_claim_naming_pid_1_or_0_holds_nothing() {
        for pid in ["0", "1"] {
            assert!(
                !claim_held(&[comment("harness-bot", true, &claiming(pid))], &[]),
                "{pid}"
            );
        }
    }

    #[test]
    fn a_strangers_withdraw_does_not_release_a_live_claim() {
        let comments = [
            comment("harness-bot", true, &claiming(&live())),
            comment("stranger", false, &withdrawing(&live())),
        ];
        assert!(claim_held(&comments, &[]));
    }

    #[test]
    fn the_tokens_own_withdraw_releases_its_claim() {
        let comments = [
            comment("harness-bot", true, &claiming(&live())),
            comment("harness-bot", true, &withdrawing(&live())),
        ];
        assert!(!claim_held(&comments, &[]));
    }

    #[test]
    fn only_a_protocol_line_of_its_own_in_a_trace_block_counts() {
        let pid = live();
        for body in [
            format!("harness tick 2026-12-01T00:00:00Z pid {pid} claiming"),
            trace(&format!("quoted: harness tick x pid {pid} claiming")),
            format!(
                "<details><summary>Notes</summary>\nharness tick x pid {pid} claiming\n</details>"
            ),
        ] {
            assert!(
                !claim_held(&[comment("harness-bot", true, &body)], &[]),
                "{body}"
            );
        }
    }

    #[test]
    fn a_withdraw_needs_its_harness_tick_line() {
        let comments = [
            comment("harness-bot", true, &claiming(&live())),
            comment(
                "harness-bot",
                true,
                &trace(&format!("pid {} pausing", live())),
            ),
        ];
        assert!(claim_held(&comments, &[]));
    }

    #[test]
    fn the_supervisors_comments_hold_and_free_nothing() {
        let posted = |plan: crate::answer::Plan| plan.comment.unwrap_or_default();
        let note = posted(
            crate::answer::plan(
                &crate::answer::Action::Comment {
                    issue: 7,
                    body: "Waiting on the review.".to_owned(),
                },
                &std::collections::BTreeSet::new(),
                "ai:operator",
            )
            .unwrap(),
        );
        // As if the supervisor's checks let a trace block through.
        let forged = format!("{note}\n{}", claiming(&live()));
        assert!(!claim_held(&[comment("harness-bot", true, &forged)], &[]));
    }

    #[cfg(unix)]
    #[test]
    fn another_users_process_is_no_ticks() {
        use rustix::io::Errno;
        assert!(signalled(Ok(()), false));
        assert!(!signalled(Err(Errno::PERM), false));
        assert!(signalled(Err(Errno::PERM), true));
        assert!(!signalled(Err(Errno::SRCH), true));
    }

    #[test]
    fn a_comment_that_does_not_say_who_wrote_it_does_not_read() {
        let text = r#"[{"author":{"login":"harness-bot"},"body":"x"}]"#;
        assert!(serde_json::from_str::<Vec<Comment>>(text).is_err());
    }

    #[test]
    fn gh_comments_read_with_and_without_an_author() {
        let text = r#"[{"author":{"login":"harness-bot"},"authorAssociation":"OWNER","body":"x","viewerDidAuthor":true},
            {"author":null,"authorAssociation":"NONE","body":"y","viewerDidAuthor":false}]"#;
        let comments: Vec<Comment> = serde_json::from_str(text).unwrap();
        assert!(comments[0].viewer_did_author);
        assert_eq!(
            comments[0].author.as_ref().map(|a| a.login.as_str()),
            Some("harness-bot")
        );
        assert!(comments[1].author.is_none());
    }
}
