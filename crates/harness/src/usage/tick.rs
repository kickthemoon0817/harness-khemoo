//! `harness usage check` without `--agent`, run in a tick's own shell before it starts any build,
//! suite, long run or agent: the operators' and the supervisor's notes on the issue the tick
//! claimed, then the stand-down test for the agent the tick runs.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use crate::config::{Config, derived_repo, env_nonempty};
use crate::dashboard::command::{self, Environment, MAX_OUTPUT_BYTES};
use crate::dashboard::files;
use crate::process;

/// How long GitHub may take to list an issue's comments.
const GH_TIMEOUT: Duration = Duration::from_secs(15);
/// How many of the caller's ancestors may hold the claim.
const CLAIM_DEPTH: usize = 6;
/// What the operators' filter reads of the comments.
const COMMENTS_LIMIT: usize = 4 << 20;
/// Each comment's first line, cut, is all the filter reads, so a run of huge comments cannot crowd
/// a ruling out.
const COMMENT_FIELDS: &str = r#".[] | {created_at, author_association, issue_url, user: {login: .user.login}, body: ((.body // "") | split("\n")[0] | .[0:400])}"#;

/// A tick's claim: its issue, its tick's pid and when it was taken.
struct Claim {
    issue: String,
    pid: String,
    since: String,
}

/// What gh may need from harness.env besides the token: an Enterprise host, its own config, a proxy.
const GH_PASSED: [&str; 5] = [
    "GH_HOST",
    "GH_CONFIG_DIR",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
];

/// The keys this reads from harness.env (`crate::config`).
fn wanted(key: &str) -> bool {
    key.starts_with("USAGE_")
        || key.starts_with("SEAT_")
        || GH_PASSED.contains(&key)
        || [
            "AGENT_ACCOUNTS_DIR",
            "HARNESS_STATE",
            "TICK_AGENT",
            "GH_REPO",
            "GH_TOKEN",
            "OPERATOR_LOGINS",
            "SUPERVISOR",
            "HARNESS_PATH",
        ]
        .contains(&key)
}

pub fn check() -> ExitCode {
    let config = match Config::load(wanted) {
        Ok(config) => config,
        Err(message) => {
            eprintln!("harness usage: {message}");
            return ExitCode::from(2);
        }
    };
    // Where the tick's claim was taken (`crate::ticks::tick_state`).
    let state = crate::ticks::tick_state().unwrap_or_else(|| config.state());
    if let Some(claim) = find_claim(&state.join("locks"), process::parent_of_self()) {
        operator_notes(&config, &state, &claim);
        supervisor_notes(&config, &claim);
    }
    let agent = agent_of(
        env_nonempty("HARNESS_TICK").as_deref(),
        &state.display().to_string(),
        env_nonempty("FLEET_ADAPTER")
            .or_else(|| config.as_sourced("TICK_AGENT"))
            .as_deref(),
    );
    // The test itself runs as `--agent` would, with the usage keys in its environment, so the
    // fetch command it may run reads them as the launcher's fetch does.
    let mut command = std::process::Command::new(
        std::env::current_exe().unwrap_or_else(|_| PathBuf::from(config.harness_bin())),
    );
    command.args(["usage", "check", "--agent", &agent]);
    for key in config.keys().filter(|key| {
        key.starts_with("USAGE_") || key.starts_with("SEAT_") || *key == "AGENT_ACCOUNTS_DIR"
    }) {
        if let Some(value) = config.get(key) {
            command.env(key, value);
        }
    }
    run_in_place(&mut command)
}

#[cfg(unix)]
fn run_in_place(command: &mut std::process::Command) -> ExitCode {
    use std::os::unix::process::CommandExt;
    let error = command.exec();
    eprintln!("harness usage: {error}");
    ExitCode::from(2)
}

#[cfg(not(unix))]
fn run_in_place(command: &mut std::process::Command) -> ExitCode {
    match command.status() {
        Ok(status) => ExitCode::from(
            status
                .code()
                .and_then(|code| u8::try_from(code).ok())
                .unwrap_or(2),
        ),
        Err(error) => {
            eprintln!("harness usage: {error}");
            ExitCode::from(2)
        }
    }
}

/// The agent the tick runs: the one its `HARNESS_TICK` marker names for this state directory,
/// `agent@account` on an account, else `fallback` (fleetd's adapter, else `TICK_AGENT`), else
/// claude. The marker's fields after its state are fixed, and the state itself may hold spaces.
fn agent_of(marker: Option<&str>, state: &str, fallback: Option<&str>) -> String {
    if let Some(marker) = marker
        && marker.starts_with(&format!("state={state} slot="))
    {
        let head = marker
            .rsplit_once(" model=")
            .map_or(marker, |(head, _)| head);
        return head
            .rsplit_once(" agent=")
            .map_or(head, |(_, agent)| agent)
            .to_owned();
    }
    fallback.unwrap_or("claude").to_owned()
}

/// The claim of the tick this runs under: the first claim, by file name, whose pid is the nearest
/// of `from` and its ancestors, at most [`CLAIM_DEPTH`] of them, to hold one.
fn find_claim(locks: &Path, from: u32) -> Option<Claim> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(locks)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("claim."))
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    let claims: Vec<Claim> = paths
        .iter()
        .filter_map(|path| files::read_text_limited(path, 4096).ok())
        .filter_map(|text| {
            let line = text.lines().next()?.trim();
            let (issue, rest) = line.split_once(char::is_whitespace)?;
            let rest = rest.trim_start();
            let (pid, since) = rest
                .split_once(char::is_whitespace)
                .map_or((rest, ""), |(pid, since)| (pid, since.trim()));
            Some(Claim {
                issue: issue.to_owned(),
                pid: pid.to_owned(),
                since: since.to_owned(),
            })
        })
        .collect();
    let mut pid = from;
    for _ in 0..CLAIM_DEPTH {
        let text = pid.to_string();
        if let Some(index) = claims.iter().position(|claim| claim.pid == text) {
            return claims.into_iter().nth(index);
        }
        pid = process::stat(pid)?.parent.filter(|parent| *parent > 1)?;
    }
    None
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// The repository the comments are read from, as lib/instance.sh's `harness_load` arrives at it.
fn repository(config: &Config) -> Option<String> {
    Some(derived_repo(config.home(), &env_nonempty)).filter(|repo| !repo.is_empty())
}

/// A ruling posted after a tick's claim binds that tick, so this names each operator's Operator
/// comment on the claimed issue that is newer than the claim, once per tick. Anyone can comment on
/// a public repository: only an operator's count (`crate::operator`). Never fatal; silent when no
/// repository, token or answer is found.
fn operator_notes(config: &Config, state: &Path, claim: &Claim) {
    let Some(repo) = repository(config) else {
        return;
    };
    let seen = state
        .join("operator-seen")
        .join(format!("{}.{}", claim.issue, claim.pid));
    let since = files::read_text_limited(&seen, 4096)
        .ok()
        .map(|text| text.trim_end_matches('\n').to_owned())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| claim.since.clone());
    let iso_like = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_digit() || b"T:Z-".contains(&byte))
    };
    if !digits(&claim.issue) || !iso_like(&since) {
        return;
    }
    let argv: Vec<String> = [
        "gh",
        "api",
        "--paginate",
        &format!(
            "repos/{repo}/issues/{}/comments?since={since}&per_page=100",
            claim.issue
        ),
        "-q",
        COMMENT_FIELDS,
    ]
    .map(str::to_owned)
    .to_vec();
    // The instance's bin/ first, as the scripts run gh; the token reaches gh alone.
    let gh = match trusted_gh(config) {
        Ok(gh) => gh,
        Err(why) => {
            println!("operator notes off: {why}");
            return;
        }
    };
    let mut argv = argv;
    argv[0] = gh.display().to_string();
    let environment = Environment::Exactly(gh_environment(config));
    let Ok(output) = command::run(&argv, environment, GH_TIMEOUT, MAX_OUTPUT_BYTES) else {
        return;
    };
    if !output.success() {
        return;
    }
    let mut page = output.stdout;
    if page.len() > COMMENTS_LIMIT {
        let mut cut = COMMENTS_LIMIT;
        while !page.is_char_boundary(cut) {
            cut -= 1;
        }
        page.truncate(cut);
    }
    // Whose comments count is the installation's to say: OPERATOR_LOGINS, a rail, comes from
    // harness.env alone.
    let authors = |key: &str| config.get(key);
    let lines = match crate::operator::notes(&page, &authors, &since) {
        Ok(lines) => lines,
        Err(message) => {
            eprintln!("harness usage check: {message}");
            return;
        }
    };
    let Some(last) = lines.last() else {
        return;
    };
    let mark = last.split(' ').next().unwrap_or_default();
    if std::fs::create_dir_all(seen.parent().unwrap_or(state)).is_ok() {
        let _ = std::fs::write(&seen, format!("{mark}\n"));
    }
    println!(
        "OPERATOR: new on #{} since {since}; read these comments on the issue before you start:",
        claim.issue
    );
    for line in lines {
        println!("  {line}");
    }
}

/// The whole environment the gh that holds the token runs with. Nothing comes from the tick's:
/// a proxy, a CA file, a loader variable or a `GH_*` setting there would let the tick read or
/// redirect the token. What gh may need besides is taken from harness.env alone.
fn gh_environment(config: &Config) -> Vec<(String, String)> {
    let mut environment = vec![
        (
            "GH_TOKEN".to_owned(),
            config.get("GH_TOKEN").unwrap_or_default(),
        ),
        ("PATH".to_owned(), SYSTEM_PATH.to_owned()),
    ];
    let home = password_home();
    if let Some(home) = &home {
        environment.push(("HOME".to_owned(), home.clone()));
    }
    // Read as written: expanding them would take HOME or the instance's path from the tick, which
    // could then point gh at a config or proxy of its own.
    for key in GH_PASSED {
        if let Some(value) = config
            .file_raw(key)
            .filter(|value| !value.is_empty())
            .and_then(|value| home_only(value, home.as_deref()))
        {
            environment.push((key.to_owned(), value));
        }
    }
    // Windows programs cannot start their network stack without these, and they name only the
    // system's own directories.
    #[cfg(windows)]
    for key in ["SystemRoot", "windir"] {
        if let Ok(value) = std::env::var(key) {
            environment.push((key.to_owned(), value));
        }
    }
    environment
}

/// Where none is set, the directories a system's own gh is installed in.
const SYSTEM_PATH: &str =
    "/usr/local/bin:/opt/homebrew/bin:/home/linuxbrew/.linuxbrew/bin:/snap/bin:/usr/bin:/bin";

/// The gh that may be handed harness.env's token: the first on the `bin/` beside the harness.env
/// it came from, then harness.env's own `HARNESS_PATH`, else [`SYSTEM_PATH`]. Nothing of the
/// tick's environment picks it: harness.env, opened once, must be no symlink and have no other hard
/// link, so a tick cannot put the real file beside a `bin/` of its own, and the `bin/` is found
/// from the real directory of the file the token was read from ([`Config::file_dir`]); `$HOME` and `~` in `HARNESS_PATH` are this user's home from the password database,
/// never the environment's, and an entry naming any other variable is passed over. The gh must be
/// a regular file of this user or root that no one else may write to. Else why none is used.
fn trusted_gh(config: &Config) -> Result<PathBuf, String> {
    let instance_bin = config.file_dir().map_err(str::to_owned)?.join("bin");
    let path = config.file_raw("HARNESS_PATH").unwrap_or(SYSTEM_PATH);
    let dirs: Vec<PathBuf> = std::iter::once(instance_bin)
        .chain(path_dirs(path, password_home().as_deref()))
        .collect();
    dirs.iter()
        .map(|dir| dir.join("gh"))
        .find(|gh| std::fs::metadata(gh).is_ok_and(|meta| trusted(gh, &meta)))
        .ok_or_else(|| {
            let searched: Vec<String> = dirs.iter().map(|dir| dir.display().to_string()).collect();
            format!("no trusted gh in {}", searched.join(":"))
        })
}

/// The absolute directories of `path`, a leading `$HOME`, `${HOME}` or `~` read as `home`; an entry
/// that names any other variable, or `$HOME` with no home known, is passed over.
fn path_dirs(path: &str, home: Option<&str>) -> Vec<PathBuf> {
    path.split(':')
        .filter_map(|entry| home_only(entry, home))
        .filter(|entry| entry.starts_with('/'))
        .map(PathBuf::from)
        .collect()
}

/// `value` with a leading `$HOME`, `${HOME}` or `~` read as `home`, or `None` when it names any
/// other variable, or `$HOME` with no home known: the tick's environment decides nothing here.
fn home_only(value: &str, home: Option<&str>) -> Option<String> {
    let value = home
        .and_then(|home| {
            ["${HOME}", "$HOME", "~"].iter().find_map(|name| {
                value
                    .strip_prefix(name)
                    .filter(|rest| rest.is_empty() || rest.starts_with('/'))
                    .map(|rest| format!("{home}{rest}"))
            })
        })
        .unwrap_or_else(|| value.to_owned());
    (!value.contains('$') && !value.starts_with('~')).then_some(value)
}

/// This user's home directory from the password database.
#[cfg(unix)]
fn password_home() -> Option<String> {
    nix::unistd::User::from_uid(nix::unistd::Uid::current())
        .ok()
        .flatten()
        .map(|user| user.dir.display().to_string())
}

#[cfg(not(unix))]
fn password_home() -> Option<String> {
    None
}

#[cfg(unix)]
fn trusted(path: &Path, meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.is_file()
        && (meta.uid() == 0 || crate::os::owned_by_me(path, meta))
        && !crate::os::others_may_write(path, meta)
}

/// Windows' ACLs are not read here, so no gh is trusted with the token there.
#[cfg(not(unix))]
fn trusted(_path: &Path, _meta: &std::fs::Metadata) -> bool {
    false
}

/// The supervisor's notes on this tick's issue, and a stop it named this tick in, each once per
/// tick, with `SUPERVISOR=1` only. Never fatal.
fn supervisor_notes(config: &Config, claim: &Claim) {
    if config.get("SUPERVISOR").as_deref() != Some("1") {
        return;
    }
    if let (Ok(issue), Ok(tick)) = (claim.issue.parse(), claim.pid.parse()) {
        crate::directive::tick_notes(issue, tick);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_path_names_this_users_home_and_no_other_variable() {
        assert_eq!(
            path_dirs(
                "$HOME/.local/bin:~/bin:${HOME}:/usr/bin:$GOPATH/bin:rel",
                Some("/home/u")
            ),
            ["/home/u/.local/bin", "/home/u/bin", "/home/u", "/usr/bin"].map(PathBuf::from)
        );
        assert_eq!(
            path_dirs("$HOME/.local/bin:/bin", None),
            [PathBuf::from("/bin")]
        );
    }

    #[test]
    fn a_value_passed_to_gh_names_this_users_home_and_no_other_variable() {
        let home = Some("/home/u");
        assert_eq!(home_only("~/ghcfg", home).as_deref(), Some("/home/u/ghcfg"));
        assert_eq!(
            home_only("http://proxy.example:3128", home).as_deref(),
            Some("http://proxy.example:3128")
        );
        assert_eq!(home_only("$EVIL_HOST", home), None);
        assert_eq!(home_only("$HARNESS_INSTANCE_DIR/gh", home), None);
        assert_eq!(home_only("~/ghcfg", None), None);
    }

    #[test]
    fn the_marker_names_the_agent_for_its_own_state() {
        let marker = "state=/s t slot=2 agent=claude@work model=opus kind=work";
        assert_eq!(agent_of(Some(marker), "/s t", None), "claude@work");
        assert_eq!(agent_of(Some(marker), "/other", Some("codex")), "codex");
        assert_eq!(agent_of(None, "/s t", None), "claude");
    }

    #[test]
    fn the_nearest_ancestor_with_a_claim_holds_it() {
        let dir = std::env::temp_dir().join(format!("tick-claim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let me = std::process::id();
        let mut child = process::tests::sleeper();
        std::fs::write(
            dir.join("claim.9"),
            format!("9 {me} 2026-11-28T00:00:00Z\n"),
        )
        .unwrap();
        let parents = find_claim(&dir, child.id()).map(|claim| (claim.issue, claim.since));
        std::fs::write(
            dir.join("claim.8"),
            format!("8 {} 2026-11-29T00:00:00Z\n", child.id()),
        )
        .unwrap();
        let own = find_claim(&dir, child.id()).map(|claim| claim.issue);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(
            parents,
            Some(("9".to_owned(), "2026-11-28T00:00:00Z".to_owned()))
        );
        assert_eq!(own.as_deref(), Some("8"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(find_claim(&dir, me).is_none());
    }
}
