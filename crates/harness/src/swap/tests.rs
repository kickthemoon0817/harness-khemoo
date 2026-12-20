//! The swap against fake stores: files in a scratch home, a fake security(1) keeping each Keychain
//! item as a file named for its service, and a fake secret-tool(1) keeping agy's one item. Each
//! fake records its arguments, never its stdin, so a test can see no sign-in reached a command
//! line.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::accounts::tests::write_executable;

struct Scratch {
    root: PathBuf,
    _serial: std::sync::MutexGuard<'static, ()>,
}

/// The tests that run fake tools run one at a time: a pipe one test makes can be copied into a
/// process another forks at that moment, and a fake reading its stdin to its end would wait on it.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Scratch {
    fn new(name: &str) -> Self {
        let serial = SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = std::env::temp_dir().join(format!("swap-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["home", "agents", "keychain"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        write_executable(
            &root.join("security"),
            &format!(
                r#"#!/usr/bin/env bash
k='{keychain}'
echo "$*" >> '{argv}'
if [ "$1" = -i ]; then
    read -r line
    eval "set -- $line"
fi
cmd=$1; shift
while [ $# -gt 0 ]; do
    case $1 in -s) service=$2; shift ;; -w) data=$2; shift ;; -a) shift ;; esac
    shift
done
case $cmd in
    find-generic-password)
        [ -e "$k/$service" ] || exit 44
        cat "$k/$service"; echo ;;
    add-generic-password)
        [ -e "$k/../refuse-add" ] && exit 1
        printf %s "$data" > "$k/$service" ;;
    delete-generic-password)
        [ -e "$k/$service" ] || exit 44
        rm "$k/$service" ;;
esac
"#,
                keychain = root.join("keychain").display(),
                argv = root.join("argv").display(),
            ),
        );
        write_executable(
            &root.join("secret-tool"),
            &format!(
                r#"#!/usr/bin/env bash
item='{keychain}/agy'
echo "$*" >> '{argv}'
case $1 in
    lookup) [ -e "$item" ] || exit 1; [ -e "$item.locked" ] && exit 1; cat "$item" ;;
    store) cat > "$item" ;;
    clear) rm -f "$item" ;;
esac
"#,
                keychain = root.join("keychain").display(),
                argv = root.join("argv").display(),
            ),
        );
        write_executable(
            &root.join("gdbus"),
            &format!(
                r#"#!/usr/bin/env bash
item='{keychain}/agy'
echo "$*" >> '{argv}'
if [ -e "$item.locked" ]; then echo "(@ao [], [objectpath '/x/1'])"
elif [ -e "$item" ]; then echo "([objectpath '/x/1'], @ao [])"
else echo "(@ao [], @ao [])"; fi
"#,
                keychain = root.join("keychain").display(),
                argv = root.join("argv").display(),
            ),
        );
        Self {
            root,
            _serial: serial,
        }
    }

    fn host(&self, os: Os) -> Host {
        Host {
            os,
            home: self.root.join("home"),
            user: "dev-a".to_owned(),
            security: self.root.join("security").display().to_string(),
            secret_tool: self.root.join("secret-tool").display().to_string(),
            gdbus: self.root.join("gdbus").display().to_string(),
            claude_config_dir: None,
            secure_storage: None,
            codex_home: None,
            credman: false,
            agy_file_only: false,
            codex_managed: vec![self.root.join("etc/codex/requirements.toml")],
            session_bus: true,
        }
    }

    fn env(&self) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = HashMap::from([(
            "AGENT_ACCOUNTS_DIR".to_owned(),
            self.agents().display().to_string(),
        )]);
        move |name| map.get(name).cloned()
    }

    fn agents(&self) -> PathBuf {
        self.root.join("agents")
    }

    fn folder(&self, agent: &str, name: &str) -> PathBuf {
        let dir = self.agents().join(agent).join(format!("{agent}-{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        for made in [self.agents(), self.agents().join(agent), dir.clone()] {
            std::fs::set_permissions(&made, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        dir
    }

    fn keychain(&self, service: &str) -> PathBuf {
        self.root.join("keychain").join(service)
    }

    fn argv(&self) -> String {
        std::fs::read_to_string(self.root.join("argv")).unwrap_or_default()
    }
}

/// A Claude Code sign-in, as compact JSON with its keys in order, as khemoo writes it back.
fn claude(refresh: &str) -> String {
    with_mcp(refresh, None)
}

/// A sign-in beside the machine's MCP sign-ins of `mcp`.
fn with_mcp(refresh: &str, mcp: Option<&str>) -> String {
    let mut value = serde_json::json!({"claudeAiOauth": {
        "accessToken": format!("sk-ant-oat01-{refresh}"),
        "refreshToken": format!("sk-ant-ort01-{refresh}"),
        "expiresAt": 1,
    }});
    if let Some(mcp) = mcp {
        value["mcpOAuth"] = serde_json::json!({"server": {"accessToken": format!("mcp-{mcp}")}});
    }
    value.to_string()
}

fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn assert_swapped(result: Result<Done, String>) {
    match result {
        Ok(Done::Swapped { .. }) => {}
        other => panic!("not swapped: {other:?}"),
    }
}

/// No tick runs on any account.
const IDLE: &dyn Fn(&[String]) -> Result<(), String> = &|_| Ok(());

/// No process runs.
fn none_running() -> Vec<Proc> {
    Vec::new()
}

fn run(
    scratch: &Scratch,
    host: &Host,
    agent: &str,
    target: &str,
    adopt: Option<&str>,
) -> Result<Done, String> {
    let checks = Checks {
        idle: IDLE,
        processes: &none_running,
    };
    use_account(&scratch.env(), host, agent, target, adopt, &checks)
}

#[test]
fn claude_swaps_into_the_default_file_and_back_and_marks_the_default() {
    let scratch = Scratch::new("claude-files");
    let host = scratch.host(Os::Linux);
    let default = scratch.root.join("home/.claude/.credentials.json");
    std::fs::create_dir_all(default.parent().unwrap()).unwrap();
    std::fs::write(&default, claude("default")).unwrap();
    let work = scratch.folder("claude", "work");
    let home = scratch.folder("claude", "home");
    std::fs::write(work.join(".credentials.json"), claude("work")).unwrap();

    let error = run(&scratch, &host, "claude", "work", None).unwrap_err();
    assert!(error.contains("--adopt <name> claude@work"), "{error}");
    assert_eq!(read(&default), Some(claude("default")), "nothing moved");

    let error = run(&scratch, &host, "claude", "work", Some("home")).unwrap_err();
    assert!(error.contains("already exists"), "{error}");
    std::fs::remove_dir(&home).unwrap();
    assert_swapped(run(&scratch, &host, "claude", "work", Some("home")));
    assert_eq!(read(&default), Some(claude("work")));
    assert_eq!(
        read(&home.join(".credentials.json")),
        Some(claude("default"))
    );
    assert_eq!(read(&work.join(".credentials.json")), None);
    let marker = scratch.agents().join("claude/.default");
    assert_eq!(read(&marker).as_deref(), Some("work\n"));
    for file in [&marker, &default, &home.join(".credentials.json")] {
        assert_eq!(mode(file), 0o600, "{}", file.display());
    }
    assert_eq!(mode(&home), 0o700);
    assert!(!scratch.agents().join("claude").join(JOURNAL).exists());
    for lock in [
        scratch.root.join("home/.claude/.oauth_refresh.lock"),
        scratch.root.join("home/.claude.lock"),
        scratch.root.join("home/.claude/.storage-write.lock"),
        work.join(".oauth_refresh.lock"),
        PathBuf::from(format!("{}.lock", work.display())),
    ] {
        assert!(!lock.exists(), "{} is given back", lock.display());
    }

    assert_eq!(
        run(&scratch, &host, "claude", "work", None),
        Ok(Done::Already)
    );
    assert_swapped(run(&scratch, &host, "claude", "home", None));
    assert_eq!(read(&default), Some(claude("default")));
    assert_eq!(read(&work.join(".credentials.json")), Some(claude("work")));
    assert_eq!(read(&home.join(".credentials.json")), None);
    assert_eq!(read(&marker).as_deref(), Some("home\n"));
}

#[test]
fn a_held_claude_lock_stops_the_swap_before_anything_moves() {
    let scratch = Scratch::new("claude-lock");
    let host = scratch.host(Os::Linux);
    let default = scratch.root.join("home/.claude/.credentials.json");
    std::fs::create_dir_all(default.parent().unwrap()).unwrap();
    std::fs::write(&default, claude("default")).unwrap();
    let work = scratch.folder("claude", "work");
    std::fs::write(work.join(".credentials.json"), claude("work")).unwrap();
    std::fs::create_dir(scratch.root.join("home/.claude/.oauth_refresh.lock")).unwrap();
    let error = run(&scratch, &host, "claude", "work", Some("home")).unwrap_err();
    assert!(error.contains(".oauth_refresh.lock is held"), "{error}");
    assert_eq!(read(&default), Some(claude("default")));
    assert_eq!(read(&work.join(".credentials.json")), Some(claude("work")));
    assert!(
        scratch
            .root
            .join("home/.claude/.oauth_refresh.lock")
            .is_dir(),
        "another's lock is never taken over"
    );
}

#[test]
fn on_macos_the_keychain_is_written_through_stdin_and_a_folder_gets_its_file() {
    let scratch = Scratch::new("claude-keychain");
    let host = scratch.host(Os::Mac);
    let work = scratch.folder("claude", "work");
    let home_dir = scratch.agents().join("claude/claude-home");
    let work_item = scratch.keychain(&crate::khemoo::keychain_service(&work));
    std::fs::write(
        scratch.keychain("Claude Code-credentials"),
        claude("default"),
    )
    .unwrap();
    std::fs::write(&work_item, claude("work")).unwrap();

    assert_swapped(run(&scratch, &host, "claude", "work", Some("home")));
    assert_eq!(
        read(&scratch.keychain("Claude Code-credentials")),
        Some(claude("work"))
    );
    assert!(!work_item.exists(), "the folder's own item is deleted");
    assert_eq!(
        read(&home_dir.join(".credentials.json")),
        Some(claude("default")),
        "a sign-in moved into a folder goes to its file"
    );
    assert_swapped(run(&scratch, &host, "claude", "home", None));
    assert_eq!(
        read(&scratch.keychain("Claude Code-credentials")),
        Some(claude("default"))
    );
    assert_eq!(read(&work.join(".credentials.json")), Some(claude("work")));
    assert!(!home_dir.join(".credentials.json").exists());

    let argv = scratch.argv();
    assert!(argv.contains("-i"), "{argv}");
    for secret in ["sk-ant", "sk-ant-ort01-work"] {
        assert!(
            !argv.contains(secret),
            "{secret} reached a command line: {argv}"
        );
    }
}

#[test]
fn a_store_whose_two_places_both_hold_one_is_left_alone() {
    let scratch = Scratch::new("claude-both");
    let host = scratch.host(Os::Mac);
    let work = scratch.folder("claude", "work");
    std::fs::write(
        scratch.keychain(&crate::khemoo::keychain_service(&work)),
        claude("work"),
    )
    .unwrap();
    std::fs::write(work.join(".credentials.json"), claude("older")).unwrap();
    let error = run(&scratch, &host, "claude", "work", None).unwrap_err();
    assert!(error.contains("both the Keychain item"), "{error}");
    assert!(!error.contains("sk-ant"), "{error}");
    let hexed = scratch.keychain("Claude Code-credentials");
    std::fs::remove_file(work.join(".credentials.json")).unwrap();
    std::fs::write(&hexed, "7b22636c61756465416922").unwrap();
    let error = run(&scratch, &host, "claude", "work", None).unwrap_err();
    assert!(error.contains("does not hold claude's JSON"), "{error}");
    assert_eq!(read(&hexed).as_deref(), Some("7b22636c61756465416922"));
}

#[test]
fn a_busy_account_or_a_codex_on_a_moved_store_is_refused() {
    let scratch = Scratch::new("busy");
    let host = scratch.host(Os::Linux);
    let default = scratch.root.join("home/.codex/auth.json");
    std::fs::create_dir_all(default.parent().unwrap()).unwrap();
    std::fs::write(&default, r#"{"tokens": {"refresh_token": "rt-default"}}"#).unwrap();
    let work = scratch.folder("codex", "work");
    std::fs::write(
        work.join("auth.json"),
        r#"{"tokens": {"refresh_token": "rt-work"}}"#,
    )
    .unwrap();
    let busy = |keys: &[String]| {
        if keys.contains(&"codex@work".to_owned()) {
            Err("codex@work runs 1 live tick(s), pid 7".to_owned())
        } else {
            Ok(())
        }
    };
    let none = Vec::new;
    let checks = Checks {
        idle: &busy,
        processes: &none,
    };
    let error = use_account(
        &scratch.env(),
        &host,
        "codex",
        "work",
        Some("home"),
        &checks,
    )
    .unwrap_err();
    assert!(error.contains("live tick"), "{error}");
    let running = || {
        vec![Proc {
            pid: 9,
            name: "codex".to_owned(),
            env: Some(Vec::new()),
        }]
    };
    let checks = Checks {
        idle: IDLE,
        processes: &running,
    };
    let error = use_account(
        &scratch.env(),
        &host,
        "codex",
        "work",
        Some("home"),
        &checks,
    )
    .unwrap_err();
    assert!(
        error.contains("codex (pid 9) runs on a sign-in this moves"),
        "{error}"
    );
    assert_eq!(
        read(&default).as_deref(),
        Some(r#"{"tokens": {"refresh_token": "rt-default"}}"#)
    );
    assert!(work.join("auth.json").exists());
    assert!(
        !scratch.agents().join("codex/codex-home").exists(),
        "a refused use adopts nothing"
    );
    assert_swapped(run(&scratch, &host, "codex", "work", Some("home")));
    assert_eq!(
        read(&scratch.agents().join("codex/codex-home/auth.json")).as_deref(),
        Some(r#"{"tokens": {"refresh_token": "rt-default"}}"#)
    );
    assert_eq!(
        read(&default).as_deref(),
        Some(r#"{"tokens": {"refresh_token": "rt-work"}}"#)
    );
    for lock in ["auth.lock", "auth.json.lock"] {
        assert!(
            scratch.root.join("home/.codex").join(lock).is_file(),
            "{lock}"
        );
    }
}

#[test]
fn a_codex_keeping_its_sign_in_in_the_keyring_is_refused() {
    let scratch = Scratch::new("codex-keyring");
    let host = scratch.host(Os::Linux);
    let codex = scratch.root.join("home/.codex");
    std::fs::create_dir_all(&codex).unwrap();
    std::fs::write(codex.join("auth.json"), r#"{"tokens": {}}"#).unwrap();
    scratch.folder("codex", "work");
    for (line, refused) in [
        ("cli_auth_credentials_store = \"keyring\"", true),
        (
            "[profiles.x]\ncli_auth_credentials_store = 'auto' # comment",
            true,
        ),
        ("cli_auth_credentials_store = \"file\"", false),
    ] {
        std::fs::write(codex.join("config.toml"), line).unwrap();
        let result = default_store(&host, "codex");
        assert_eq!(result.is_err(), refused, "{line}");
    }
}

/// The stores as an interrupted swap of claude@home to claude@work left them.
fn interrupted(name: &str, phase: Phase) -> (Scratch, PathBuf, PathBuf, PathBuf) {
    let scratch = Scratch::new(name);
    let default = scratch.root.join("home/.claude/.credentials.json");
    std::fs::create_dir_all(default.parent().unwrap()).unwrap();
    let work = scratch.folder("claude", "work");
    let home = scratch.folder("claude", "home");
    std::fs::write(scratch.agents().join("claude/.default"), "home\n").unwrap();
    let (d, w) = (Secret(claude("default")), Secret(claude("work")));
    let journal = Journal {
        from: Some("home".to_owned()),
        to: "work".to_owned(),
        phase,
        before: Some(d.digest()),
        moving: Some(w.digest()),
    };
    std::fs::write(
        scratch.agents().join("claude").join(JOURNAL),
        serde_json::to_string(&journal).unwrap(),
    )
    .unwrap();
    (scratch, default, work, home)
}

#[test]
fn an_interrupted_swap_is_completed_from_its_journal() {
    let (scratch, default, work, home) = interrupted("saved", Phase::Saved);
    let host = scratch.host(Os::Linux);
    std::fs::write(&default, claude("default")).unwrap();
    std::fs::write(home.join(".credentials.json"), claude("default")).unwrap();
    std::fs::write(work.join(".credentials.json"), claude("work")).unwrap();
    let dir = scratch.agents().join("claude");
    assert!(
        in_progress("claude", Some(&dir)).is_some_and(|why| why.contains("interrupted")),
        "no tick starts on a claude account meanwhile"
    );
    assert_eq!(
        run(&scratch, &host, "claude", "work", None),
        Ok(Done::Already)
    );
    assert_eq!(read(&default), Some(claude("work")));
    assert_eq!(
        read(&home.join(".credentials.json")),
        Some(claude("default"))
    );
    assert!(!work.join(".credentials.json").exists());
    assert_eq!(read(&dir.join(".default")).as_deref(), Some("work\n"));
    assert!(in_progress("claude", Some(&dir)).is_none());

    drop(scratch);
    let (scratch, default, work, home) = interrupted("moved", Phase::Moved);
    std::fs::write(&default, claude("work")).unwrap();
    std::fs::write(home.join(".credentials.json"), claude("default")).unwrap();
    std::fs::write(work.join(".credentials.json"), claude("work")).unwrap();
    assert_eq!(
        run(&scratch, &scratch.host(Os::Linux), "claude", "work", None),
        Ok(Done::Already)
    );
    assert!(!work.join(".credentials.json").exists());

    drop(scratch);
    let (scratch, default, work, _home) = interrupted("written", Phase::Saved);
    // The default store was written and the journal was not.
    std::fs::write(&default, claude("work")).unwrap();
    std::fs::write(work.join(".credentials.json"), claude("work")).unwrap();
    assert_eq!(
        run(&scratch, &scratch.host(Os::Linux), "claude", "work", None),
        Ok(Done::Already)
    );
    assert_eq!(read(&default), Some(claude("work")));
}

#[test]
fn an_interrupted_swap_that_had_moved_nothing_is_undone_and_the_next_one_runs() {
    let (scratch, default, work, home) = interrupted("begun", Phase::Begun);
    std::fs::write(&default, claude("default")).unwrap();
    std::fs::write(home.join(".credentials.json"), claude("default")).unwrap();
    std::fs::write(work.join(".credentials.json"), claude("work")).unwrap();
    let host = scratch.host(Os::Linux);
    assert_swapped(run(&scratch, &host, "claude", "work", None));
    assert_eq!(read(&default), Some(claude("work")));
    assert_eq!(
        read(&home.join(".credentials.json")),
        Some(claude("default"))
    );
}

#[test]
fn an_interrupted_swap_whose_stores_changed_since_is_left_for_the_owner() {
    let (scratch, default, work, home) = interrupted("changed", Phase::Saved);
    std::fs::write(&default, claude("renewed")).unwrap();
    std::fs::write(home.join(".credentials.json"), claude("default")).unwrap();
    std::fs::write(work.join(".credentials.json"), claude("work")).unwrap();
    let error = run(&scratch, &scratch.host(Os::Linux), "claude", "work", None).unwrap_err();
    assert!(error.contains("cannot be completed"), "{error}");
    assert!(!error.contains("sk-ant"), "{error}");
    assert_eq!(
        read(&default),
        Some(claude("renewed")),
        "nothing more moved"
    );
    assert_eq!(read(&work.join(".credentials.json")), Some(claude("work")));
    assert!(scratch.agents().join("claude").join(JOURNAL).exists());
}

fn agy_token(name: &str) -> String {
    format!("go-keyring-base64:{name}")
}

#[test]
fn agy_signs_in_a_new_account_and_puts_the_saved_one_back_when_none_is_made() {
    let scratch = Scratch::new("agy");
    let host = scratch.host(Os::Mac);
    let item = scratch.keychain("gemini");
    std::fs::write(&item, agy_token("one")).unwrap();
    let one = scratch.agents().join("agy/agy-one");
    std::fs::create_dir_all(&one).unwrap();
    for dir in [scratch.agents(), scratch.agents().join("agy"), one.clone()] {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let checks = Checks {
        idle: IDLE,
        processes: &none_running,
    };
    let env = scratch.env();
    let signs_in = || {
        assert!(!item.exists(), "agy starts with its store empty");
        std::fs::write(&item, agy_token("two")).unwrap();
        Ok(true)
    };
    assert_eq!(add_agy(&env, &host, "two", &checks, &signs_in), Ok(true));
    assert_eq!(read(&item), Some(agy_token("two")));
    assert_eq!(read(&one.join(AGY_SAVED)), Some(agy_token("one")));
    assert_eq!(mode(&one.join(AGY_SAVED)), 0o600);
    assert_eq!(accounts::agy_name(&env).unwrap().as_deref(), Some("two"));

    assert_swapped(run(&scratch, &host, "agy", "one", None));
    assert_eq!(read(&item), Some(agy_token("one")));
    assert_eq!(
        read(&scratch.agents().join("agy/agy-two").join(AGY_SAVED)),
        Some(agy_token("two"))
    );

    let gives_up = || Ok(false);
    assert_eq!(add_agy(&env, &host, "three", &checks, &gives_up), Ok(false));
    assert_eq!(
        read(&item),
        Some(agy_token("one")),
        "the saved one is put back"
    );
    assert!(!one.join(AGY_SAVED).exists());
    assert_eq!(accounts::agy_name(&env).unwrap().as_deref(), Some("one"));

    let desktop = || {
        vec![Proc {
            pid: 5,
            name: "antigravity".to_owned(),
            env: None,
        }]
    };
    let checks = Checks {
        idle: IDLE,
        processes: &desktop,
    };
    let error = use_account(&env, &host, "agy", "two", None, &checks).unwrap_err();
    assert!(error.contains("antigravity (pid 5) runs"), "{error}");
    assert_eq!(read(&item), Some(agy_token("one")));
}

#[test]
fn agy_on_linux_goes_through_secret_tool_with_the_sign_in_on_stdin() {
    let scratch = Scratch::new("agy-linux");
    let host = scratch.host(Os::Linux);
    std::fs::write(scratch.keychain("agy"), agy_token("one")).unwrap();
    let one = scratch.agents().join("agy/agy-one");
    let two = scratch.agents().join("agy/agy-two");
    for dir in [&one, &two] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for dir in [
        scratch.agents(),
        scratch.agents().join("agy"),
        one.clone(),
        two.clone(),
    ] {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(scratch.agents().join("agy/.default"), "one\n").unwrap();
    std::fs::write(two.join(AGY_SAVED), agy_token("two")).unwrap();
    assert_swapped(run(&scratch, &host, "agy", "two", None));
    assert_eq!(read(&scratch.keychain("agy")), Some(agy_token("two")));
    assert_eq!(read(&one.join(AGY_SAVED)), Some(agy_token("one")));
    assert!(!scratch.argv().contains("go-keyring"), "{}", scratch.argv());
}

#[test]
fn a_claude_accounts_fetch_reads_the_default_store_while_it_holds_its_sign_in() {
    let scratch = Scratch::new("fetch");
    let work = scratch.folder("claude", "work");
    assert_eq!(claude_default_stores(&work), None);
    std::fs::write(scratch.agents().join("claude/.default"), "work\n").unwrap();
    let stores = claude_default_stores(&work).unwrap();
    let file = crate::usage::claude::Store::File(
        accounts::default_dir("claude")
            .unwrap()
            .join(".credentials.json"),
    );
    assert_eq!(stores.last(), Some(&file));
    assert_eq!(stores.len(), if Os::HOST == Os::Mac { 2 } else { 1 });
    assert_eq!(
        claude_default_stores(&scratch.folder("claude", "home")),
        None,
        "another account reads its own"
    );
}

#[test]
fn no_tick_is_handed_an_account_while_a_swap_holds_its_agents_lock() {
    let scratch = Scratch::new("in-progress");
    let host = scratch.host(Os::Linux);
    scratch.folder("claude", "work");
    let dir = scratch.agents().join("claude");
    let env = scratch.env();
    let agent = Agent {
        host: &host,
        env: &env,
        name: "claude".to_owned(),
        dir: dir.clone(),
    };
    assert_eq!(in_progress("claude", Some(&dir)), None);
    let held = swap_lock(&agent).unwrap();
    assert!(
        in_progress("claude", Some(&dir)).is_some_and(|why| why.contains("is moving")),
        "{:?}",
        in_progress("claude", Some(&dir))
    );
    drop(held);
    assert_eq!(in_progress("claude", Some(&dir)), None);
}

#[test]
fn a_running_codex_is_found_with_the_codex_home_it_runs_on() {
    let scratch = Scratch::new("procs");
    let codex = scratch.root.join("codex");
    std::fs::copy("/bin/sleep", &codex).unwrap();
    let mut child = std::process::Command::new(&codex)
        .arg("30")
        .env("CODEX_HOME", "/srv/agents/codex/codex-work")
        .spawn()
        .unwrap();
    let pid = child.id();
    let mut found = None;
    for _ in 0..50 {
        found = processes().into_iter().find(|proc| proc.pid == pid);
        if found.as_ref().is_some_and(|proc| proc.env.is_some()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    let found = found.expect("the codex process is listed");
    assert_eq!(found.name, "codex");
    assert_eq!(
        found.var("CODEX_HOME"),
        Some("/srv/agents/codex/codex-work")
    );
}

#[test]
fn a_sign_in_too_long_for_securitys_stdin_moves_nothing() {
    let scratch = Scratch::new("too-long");
    let host = scratch.host(Os::Mac);
    let work = scratch.folder("claude", "work");
    let item = scratch.keychain(&crate::khemoo::keychain_service(&work));
    let long = format!(
        r#"{{"claudeAiOauth": {{"refreshToken": "{}"}}}}"#,
        "r".repeat(4100)
    );
    std::fs::write(&item, &long).unwrap();
    std::fs::write(
        scratch.keychain("Claude Code-credentials"),
        claude("default"),
    )
    .unwrap();
    let error = run(&scratch, &host, "claude", "work", Some("home")).unwrap_err();
    assert!(error.contains("too long to hand security(1)"), "{error}");
    assert_eq!(read(&item), Some(long));
    assert!(
        !scratch
            .agents()
            .join("claude/claude-home/.credentials.json")
            .exists()
    );
    assert!(!scratch.agents().join("claude").join(JOURNAL).exists());
}

#[test]
fn a_write_into_the_default_store_that_fails_is_undone() {
    let scratch = Scratch::new("undo");
    let host = scratch.host(Os::Mac);
    let work = scratch.folder("claude", "work");
    let item = scratch.keychain(&crate::khemoo::keychain_service(&work));
    std::fs::write(&item, claude("work")).unwrap();
    std::fs::write(
        scratch.keychain("Claude Code-credentials"),
        claude("default"),
    )
    .unwrap();
    std::fs::write(scratch.root.join("refuse-add"), "").unwrap();
    let error = run(&scratch, &host, "claude", "work", Some("home")).unwrap_err();
    assert!(error.ends_with("nothing was moved"), "{error}");
    assert_eq!(
        read(&scratch.keychain("Claude Code-credentials")),
        Some(claude("default"))
    );
    assert_eq!(read(&item), Some(claude("work")));
    assert!(
        !scratch
            .agents()
            .join("claude/claude-home/.credentials.json")
            .exists(),
        "the copy kept of the default's sign-in is removed"
    );
    assert!(!scratch.agents().join("claude").join(JOURNAL).exists());
    std::fs::remove_file(scratch.root.join("refuse-add")).unwrap();
    assert_swapped(run(&scratch, &host, "claude", "work", None));
    assert_eq!(
        read(&scratch.keychain("Claude Code-credentials")),
        Some(claude("work"))
    );
}

#[test]
fn a_bare_codex_tick_stops_a_codex_swap() {
    let scratch = Scratch::new("bare");
    let host = scratch.host(Os::Linux);
    let default = scratch.root.join("home/.codex/auth.json");
    std::fs::create_dir_all(default.parent().unwrap()).unwrap();
    std::fs::write(&default, r#"{"tokens": {}}"#).unwrap();
    let work = scratch.folder("codex", "work");
    std::fs::write(work.join("auth.json"), r#"{"tokens": {}}"#).unwrap();
    let busy = |keys: &[String]| {
        if keys.contains(&"codex".to_owned()) {
            Err("codex runs 1 live tick(s)".to_owned())
        } else {
            Ok(())
        }
    };
    let checks = Checks {
        idle: &busy,
        processes: &none_running,
    };
    let error = use_account(
        &scratch.env(),
        &host,
        "codex",
        "work",
        Some("home"),
        &checks,
    )
    .unwrap_err();
    assert!(error.contains("codex runs 1 live tick"), "{error}");
}

#[test]
fn login_and_remove_hold_off_a_use_and_are_held_off_by_one() {
    let scratch = Scratch::new("hold");
    let host = scratch.host(Os::Linux);
    scratch.folder("claude", "work");
    let dir = scratch.agents().join("claude");
    let env = scratch.env();
    let agent = Agent {
        host: &host,
        env: &env,
        name: "claude".to_owned(),
        dir: dir.clone(),
    };
    let shared = hold("claude", &dir).unwrap();
    assert!(hold("claude", &dir).is_ok(), "two of them may run at once");
    assert!(
        in_progress("claude", Some(&dir)).is_none(),
        "ticks still start"
    );
    assert!(
        swap_lock(&agent)
            .unwrap_err()
            .contains("a khemoo accounts login or remove")
    );
    drop(shared);
    let swapping = swap_lock(&agent).unwrap();
    assert!(hold("claude", &dir).unwrap_err().contains("is moving"));
    assert!(
        swap_lock(&agent)
            .unwrap_err()
            .contains("another khemoo accounts use")
    );
    drop(swapping);
    std::fs::write(dir.join(JOURNAL), "{}").unwrap();
    assert!(hold("claude", &dir).unwrap_err().contains("interrupted"));
}

#[test]
fn only_the_sign_in_moves_and_the_machines_mcp_sign_ins_stay() {
    let scratch = Scratch::new("split");
    let host = scratch.host(Os::Linux);
    let default = scratch.root.join("home/.claude/.credentials.json");
    std::fs::create_dir_all(default.parent().unwrap()).unwrap();
    std::fs::write(&default, with_mcp("default", Some("machine"))).unwrap();
    let work = scratch.folder("claude", "work");
    std::fs::write(
        work.join(".credentials.json"),
        with_mcp("work", Some("folder")),
    )
    .unwrap();
    assert_swapped(run(&scratch, &host, "claude", "work", Some("home")));
    assert_eq!(read(&default), Some(with_mcp("work", Some("machine"))));
    let folder = serde_json::json!({"mcpOAuth": {"server": {"accessToken": "mcp-folder"}}});
    assert_eq!(
        read(&work.join(".credentials.json")),
        Some(folder.to_string()),
        "what stays with the folder's store stays"
    );
    assert_eq!(
        read(
            &scratch
                .agents()
                .join("claude/claude-home/.credentials.json")
        ),
        Some(claude("default"))
    );
    assert_swapped(run(&scratch, &host, "claude", "home", None));
    assert_eq!(read(&default), Some(with_mcp("default", Some("machine"))));
    assert_eq!(
        read(&work.join(".credentials.json")),
        Some(with_mcp("work", Some("folder")))
    );
    let overflow = r#"{"claudeAiOauth": {"refreshToken": "r"}, "keychainOverflow": {"slot": 1}}"#;
    std::fs::write(&default, overflow).unwrap();
    let error = run(&scratch, &host, "claude", "work", None).unwrap_err();
    assert!(error.contains("keychainOverflow"), "{error}");
    assert_eq!(read(&default).as_deref(), Some(overflow));
}

#[test]
fn a_default_sign_in_beside_large_mcp_sign_ins_goes_out_and_comes_back() {
    let scratch = Scratch::new("owner-size");
    let host = scratch.host(Os::Mac);
    let work = scratch.folder("claude", "work");
    std::fs::write(
        scratch.keychain(&crate::khemoo::keychain_service(&work)),
        claude("work"),
    )
    .unwrap();
    // The owner's own: a 700-byte sign-in beside 2,200 bytes of MCP sign-ins.
    let mut owner: Value = serde_json::from_str(&claude(&"o".repeat(300))).unwrap();
    owner["mcpOAuth"] = serde_json::json!({"server": {"accessToken": "m".repeat(2150)}});
    let owner = owner.to_string();
    assert!(owner.len() > 2800, "{}", owner.len());
    std::fs::write(scratch.keychain("Claude Code-credentials"), &owner).unwrap();
    assert_swapped(run(&scratch, &host, "claude", "work", Some("me")));
    assert_swapped(run(&scratch, &host, "claude", "me", None));
    assert_eq!(
        read(&scratch.keychain("Claude Code-credentials")),
        Some(owner)
    );
}

#[test]
fn a_keychain_value_security_would_hand_back_as_hex_is_refused_before_anything_moves() {
    let scratch = Scratch::new("hexed");
    let host = scratch.host(Os::Mac);
    let work = scratch.folder("claude", "work");
    let item = scratch.keychain(&crate::khemoo::keychain_service(&work));
    std::fs::write(&item, claude("wörk")).unwrap();
    std::fs::write(
        scratch.keychain("Claude Code-credentials"),
        claude("default"),
    )
    .unwrap();
    let error = run(&scratch, &host, "claude", "work", Some("home")).unwrap_err();
    assert!(error.contains("give back as hex"), "{error}");
    assert_eq!(read(&item), Some(claude("wörk")));
    assert!(!scratch.agents().join("claude").join(JOURNAL).exists());
}

#[test]
fn a_default_sign_in_that_could_not_come_back_does_not_leave() {
    let scratch = Scratch::new("no-way-back");
    let host = scratch.host(Os::Mac);
    let work = scratch.folder("claude", "work");
    std::fs::write(
        scratch.keychain(&crate::khemoo::keychain_service(&work)),
        claude("work"),
    )
    .unwrap();
    let huge = claude(&"d".repeat(2100));
    std::fs::write(scratch.keychain("Claude Code-credentials"), &huge).unwrap();
    let error = run(&scratch, &host, "claude", "work", Some("me")).unwrap_err();
    assert!(error.contains("could not be put back"), "{error}");
    assert_eq!(
        read(&scratch.keychain("Claude Code-credentials")),
        Some(huge)
    );
    assert!(
        !scratch
            .agents()
            .join("claude/claude-me/.credentials.json")
            .exists()
    );
}

#[test]
fn a_moved_swap_whose_default_store_changed_since_keeps_the_folders_copy() {
    let (scratch, default, work, home) = interrupted("moved-changed", Phase::Moved);
    std::fs::write(home.join(".credentials.json"), claude("default")).unwrap();
    std::fs::write(work.join(".credentials.json"), claude("work")).unwrap();
    // Signed out of the default store after the interruption.
    let error = run(&scratch, &scratch.host(Os::Linux), "claude", "work", None).unwrap_err();
    assert!(
        error.contains("no longer holds the sign-in that moved"),
        "{error}"
    );
    assert_eq!(read(&work.join(".credentials.json")), Some(claude("work")));
    std::fs::write(&default, claude("someone-else")).unwrap();
    let error = run(&scratch, &scratch.host(Os::Linux), "claude", "work", None).unwrap_err();
    assert!(error.contains("cannot be completed"), "{error}");
    assert_eq!(read(&work.join(".credentials.json")), Some(claude("work")));
    assert!(scratch.agents().join("claude").join(JOURNAL).exists());
}

#[test]
fn a_fifo_planted_at_the_swap_lock_hangs_no_one() {
    let scratch = Scratch::new("fifo");
    scratch.folder("claude", "work");
    let dir = scratch.agents().join("claude");
    let made = std::process::Command::new("mkfifo")
        .arg(dir.join(SWAP_LOCK))
        .status()
        .unwrap();
    assert!(made.success());
    let started = Instant::now();
    assert!(
        in_progress("claude", Some(&dir)).is_some(),
        "a tick is refused"
    );
    assert!(hold("claude", &dir).is_err());
    let error = run(&scratch, &scratch.host(Os::Linux), "claude", "work", None).unwrap_err();
    assert!(error.contains(".use.lock"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(2), "nothing waited");
}

#[test]
fn the_owners_config_names_the_account_whose_sign_in_it_now_holds() {
    let scratch = Scratch::new("config");
    let host = scratch.host(Os::Linux);
    let home = scratch.root.join("home");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::write(home.join(".claude/.credentials.json"), claude("default")).unwrap();
    let account = |email: &str| serde_json::json!({"emailAddress": email, "organizationUuid": "o"});
    let config = serde_json::json!({"oauthAccount": account("me@x"), "numStartups": 7});
    std::fs::write(home.join(".claude.json"), config.to_string()).unwrap();
    let work = scratch.folder("claude", "work");
    std::fs::write(work.join(".credentials.json"), claude("work")).unwrap();
    std::fs::write(
        work.join(".claude.json"),
        serde_json::json!({"oauthAccount": account("work@x")}).to_string(),
    )
    .unwrap();
    let named = |path: &Path| -> Value {
        serde_json::from_str::<Value>(&read(path).unwrap()).unwrap()["oauthAccount"].clone()
    };
    assert_swapped(run(&scratch, &host, "claude", "work", Some("me")));
    assert_eq!(named(&home.join(".claude.json")), account("work@x"));
    let kept: Value = serde_json::from_str(&read(&home.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(kept["numStartups"], 7, "every other key is kept");
    let me = scratch.agents().join("claude/claude-me");
    assert_eq!(named(&me.join(".claude.json")), account("me@x"));
    assert!(!home.join(".claude.json.lock").exists());
    assert_swapped(run(&scratch, &host, "claude", "me", None));
    assert_eq!(named(&home.join(".claude.json")), account("me@x"));
    assert_eq!(named(&work.join(".claude.json")), account("work@x"));
}

#[test]
fn a_locked_secret_service_item_is_never_taken_for_none() {
    let scratch = Scratch::new("locked");
    let host = scratch.host(Os::Linux);
    let one = scratch.agents().join("agy/agy-one");
    let two = scratch.agents().join("agy/agy-two");
    for dir in [&one, &two] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for dir in [
        scratch.agents(),
        scratch.agents().join("agy"),
        one.clone(),
        two.clone(),
    ] {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(scratch.agents().join("agy/.default"), "one\n").unwrap();
    std::fs::write(two.join(AGY_SAVED), agy_token("two")).unwrap();
    std::fs::write(scratch.keychain("agy"), agy_token("one")).unwrap();
    std::fs::write(scratch.keychain("agy.locked"), "").unwrap();
    let error = run(&scratch, &host, "agy", "two", None).unwrap_err();
    assert!(error.contains("unlock the keyring"), "{error}");
    assert_eq!(
        read(&two.join(AGY_SAVED)),
        Some(agy_token("two")),
        "nothing moved"
    );
    assert!(!one.join(AGY_SAVED).exists());
}

#[test]
fn agy_writes_where_it_found_the_keyring_out_of_reach() {
    let scratch = Scratch::new("agy-marker");
    let host = scratch.host(Os::Linux);
    assert_eq!(default_store(&host, "agy").unwrap().write_to, 0);
    let cache = scratch.root.join("home/.gemini/antigravity-cli/cache");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join("antigravity-keyring-unavailable"), "").unwrap();
    let store = default_store(&host, "agy").unwrap();
    assert_eq!(store.places.len(), 2, "both are still read");
    assert_eq!(
        store.places[store.write_to],
        Place::File(
            scratch
                .root
                .join("home/.gemini/antigravity-cli/antigravity-oauth-token")
        )
    );
}

#[test]
fn no_sign_in_check_or_usage_fetch_reads_a_store_while_a_swap_waits() {
    let scratch = Scratch::new("readers");
    let work = scratch.folder("claude", "work");
    let seen = scratch.root.join("asked");
    let claude_bin = scratch.root.join("claude");
    write_executable(
        &claude_bin,
        &format!(
            "#!/bin/sh\necho asked >> '{}'\necho '{{\"loggedIn\": true}}'\n",
            seen.display()
        ),
    );
    let agents = scratch.agents().display().to_string();
    let bin = claude_bin.display().to_string();
    let env = move |key: &str| match key {
        "AGENT_ACCOUNTS_DIR" => Some(agents.clone()),
        "AGENT_BIN_claude" => Some(bin.clone()),
        _ => None,
    };
    let account = accounts::Account::resolve(&env, "claude", "work").unwrap();
    std::fs::write(scratch.agents().join("claude").join(JOURNAL), "{}").unwrap();
    let checked = accounts::probe(&env, &account, 5);
    assert_eq!(checked.state, accounts::SignState::Unknown);
    assert_eq!(
        checked.reason.as_deref(),
        Some("its sign-in is being moved")
    );
    assert!(!seen.exists(), "the CLI was not asked");
    let reading = scratch.root.join("state/usage/claude@work.json");
    let fetched = crate::usage::claude::Fetcher::new(&env, &account, &reading)
        .unwrap()
        .run(Instant::now() + Duration::from_secs(5));
    assert!(fetched.unwrap_err().contains("interrupted"));
    std::fs::remove_file(scratch.agents().join("claude").join(JOURNAL)).unwrap();
    assert_eq!(
        accounts::probe(&env, &account, 5).state,
        accounts::SignState::SignedIn
    );
    assert!(seen.exists());
    let _ = work;
}

#[test]
fn a_default_codex_accounts_usage_is_its_own_rollouts_only() {
    use crate::usage::sources::{Source, read as read_source};
    let scratch = Scratch::new("rollouts");
    let rollout = |sessions: &Path, used: u32, at: std::time::SystemTime| {
        let day = sessions.join("2026/12/20");
        std::fs::create_dir_all(&day).unwrap();
        // Codex names a rollout for when it began, so the newest sorts last. No line time: the
        // file's own stands for it.
        let stamp = at.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let path = day.join(format!("rollout-{stamp}.jsonl"));
        std::fs::write(
            &path,
            format!(
                r#"{{"type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"limit_id":"codex","primary":{{"used_percent":{used},"window_minutes":10080,"resets_at":4102444800}},"secondary":null}}}}}}"#
            ),
        )
        .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(at)
            .unwrap();
    };
    let used = |source: &Source| read_source(source).unwrap().windows[0].used_pct;
    let now = std::time::SystemTime::now();
    let hour = Duration::from_secs(3600);
    let default = scratch.root.join("home/.codex/sessions");
    let own = scratch.folder("codex", "work").join("sessions");
    rollout(&default, 70, now - 2 * hour);
    rollout(&own, 20, now - 3 * hour);
    let since_ms = u64::try_from(
        (now - hour)
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let source = Source::CodexSince {
        dir: default.clone(),
        since_ms,
        own,
    };
    assert!(
        (used(&source) - 20.0).abs() < f64::EPSILON,
        "the default folder's older rollout is the previous account's"
    );
    // The app server's source leaves them out too: with no reading of its own yet, it has none.
    let kept = scratch.root.join("state/usage/codex@work.json");
    let app = Source::CodexApp {
        home: default.parent().unwrap().to_owned(),
        reading: kept.clone(),
        since_ms,
    };
    assert!(read_source(&app).is_err(), "the previous account's rollout");
    rollout(&default, 40, now);
    assert!((used(&source) - 40.0).abs() < f64::EPSILON);
    assert!((used(&app) - 40.0).abs() < f64::EPSILON);

    // Read from the default home, as the plain codex seat is: both are one home, whose fetch's
    // lock is one, and which `shared_sources` refuses to two seats. Nothing here reads that home.
    let agents = scratch.agents().display().to_string();
    let state = scratch.root.join("state").display().to_string();
    let env = move |key: &str| match key {
        "AGENT_ACCOUNTS_DIR" => Some(agents.clone()),
        "HARNESS_STATE" => Some(state.clone()),
        "HOME" => std::env::var("HOME").ok(),
        _ => None,
    };
    let account = accounts::Account::resolve(&env, "codex", "work").unwrap();
    std::fs::write(scratch.agents().join("codex/.default"), "work\n").unwrap();
    let marked = account.default_since_ms().unwrap();
    let picked = crate::usage::AgentSource::for_account(&env, account.clone()).unwrap();
    let Source::CodexApp {
        home,
        reading,
        since_ms,
    } = &picked.source
    else {
        panic!("{:?}", picked.source);
    };
    assert_eq!(
        (Some(home), reading, *since_ms),
        (accounts::default_dir("codex").as_ref(), &kept, marked)
    );
    let plain = crate::usage::AgentSource::from_env(&env, "codex").unwrap();
    let Source::CodexApp { home: bare, .. } = &plain.source else {
        panic!("{:?}", plain.source);
    };
    assert_eq!(bare, home);

    // With a fetch command of its own, its rollouts alone.
    let agents = scratch.agents().display().to_string();
    let env = move |key: &str| match key {
        "AGENT_ACCOUNTS_DIR" => Some(agents.clone()),
        "USAGE_FETCH_codex_work" => Some("/nonexistent/fetch".to_owned()),
        _ => None,
    };
    let picked = crate::usage::AgentSource::for_account(&env, account).unwrap();
    assert!(
        matches!(picked.source, Source::CodexSince { .. }),
        "{:?}",
        picked.source
    );
}

#[test]
fn a_codex_accounts_fetch_waits_for_no_moving_sign_in() {
    let scratch = Scratch::new("codex-fetch");
    scratch.folder("codex", "work");
    let env = scratch.env();
    let account = accounts::Account::resolve(&env, "codex", "work").unwrap();
    let reading = scratch.root.join("state/usage/codex@work.json");
    let fetcher = crate::usage::codex::Fetcher::new(&env, &account.dir, &reading, Some(&account));
    std::fs::write(scratch.agents().join("codex").join(JOURNAL), "{}").unwrap();
    let fetched = fetcher.run(Instant::now() + Duration::from_secs(5));
    assert!(fetched.unwrap_err().contains("interrupted"));
    let held = swap_lock_file(&scratch.agents().join("codex")).unwrap();
    std::fs::remove_file(scratch.agents().join("codex").join(JOURNAL)).unwrap();
    held.lock().unwrap();
    let fetched = fetcher.run(Instant::now() + Duration::from_secs(5));
    assert!(fetched.unwrap_err().contains("moving"));
}

#[test]
fn agys_one_reading_is_the_marked_accounts_since_it_was_marked() {
    use crate::usage::{Freshness, sources};
    let scratch = Scratch::new("agy-reading");
    for name in ["one", "two"] {
        scratch.folder("agy", name);
    }
    std::fs::write(scratch.agents().join("agy/.default"), "one\n").unwrap();
    let reading = scratch.root.join("agy.json");
    let agents = scratch.agents().display().to_string();
    let source = format!("json:{}", reading.display());
    let env = move |key: &str| match key {
        "AGENT_ACCOUNTS_DIR" => Some(agents.clone()),
        "USAGE_SOURCE_agy" => Some(source.clone()),
        _ => None,
    };
    let marked = u64::try_from(
        std::fs::metadata(scratch.agents().join("agy/.default"))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let window = sources::Window {
        name: "gemini_weekly".to_owned(),
        used_pct: 25.0,
        window_minutes: 10_080,
        resets_at: None,
    };
    let now = marked / 1000;
    std::fs::write(
        &reading,
        sources::normalized_document(marked + 1, std::slice::from_ref(&window)),
    )
    .unwrap();
    let one = accounts::agy_usage(&env, "one", now).unwrap();
    assert_eq!((one.reading, one.windows.len()), (Freshness::Fresh, 1));
    let two = accounts::agy_usage(&env, "two", now).unwrap();
    assert_eq!(
        two.reading,
        Freshness::Unreadable(
            "agy's usage is agy@one's, whose sign-in agy's own store holds".to_owned()
        )
    );
    assert!(two.windows.is_empty());
    // Taken before the marker named it: the account agy's store held then.
    std::fs::write(
        &reading,
        sources::normalized_document(marked - 1000, std::slice::from_ref(&window)),
    )
    .unwrap();
    let one = accounts::agy_usage(&env, "one", now).unwrap();
    assert_eq!(
        (one.reading, one.windows.len()),
        (Freshness::Unreadable(sources::NO_READING_YET.to_owned()), 0)
    );
}

#[test]
fn agys_fetch_waits_for_no_moving_sign_in() {
    let scratch = Scratch::new("agy-fetch");
    scratch.folder("agy", "one");
    let env = scratch.env();
    let fetcher = crate::usage::agy::Fetcher::new(&env, &scratch.root.join("state/usage/agy.json"));
    std::fs::write(scratch.agents().join("agy").join(JOURNAL), "{}").unwrap();
    let fetched = fetcher.run(Instant::now() + Duration::from_secs(5));
    assert!(fetched.unwrap_err().contains("interrupted"));
}

#[test]
fn a_saved_swap_whose_target_changed_since_is_undone() {
    let (scratch, default, work, home) = interrupted("saved-changed", Phase::Saved);
    std::fs::write(&default, claude("default")).unwrap();
    std::fs::write(home.join(".credentials.json"), claude("default")).unwrap();
    std::fs::write(work.join(".credentials.json"), claude("work-again")).unwrap();
    let error = run(&scratch, &scratch.host(Os::Linux), "claude", "work", None).unwrap_err();
    assert!(error.ends_with("nothing was moved"), "{error}");
    assert_eq!(read(&default), Some(claude("default")));
    assert!(!home.join(".credentials.json").exists(), "the copy is gone");
    assert_eq!(
        read(&work.join(".credentials.json")),
        Some(claude("work-again"))
    );
    assert!(!scratch.agents().join("claude").join(JOURNAL).exists());
    assert_swapped(run(
        &scratch,
        &scratch.host(Os::Linux),
        "claude",
        "work",
        None,
    ));
    assert_eq!(read(&default), Some(claude("work-again")));
}

#[test]
fn completing_a_swap_takes_over_a_claude_lock_its_dead_run_left() {
    let (scratch, default, work, home) = interrupted("stale", Phase::Saved);
    std::fs::write(&default, claude("default")).unwrap();
    std::fs::write(home.join(".credentials.json"), claude("default")).unwrap();
    std::fs::write(work.join(".credentials.json"), claude("work")).unwrap();
    let lock = scratch.root.join("home/.claude/.oauth_refresh.lock");
    std::fs::create_dir(&lock).unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(120);
    std::fs::File::open(&lock)
        .unwrap()
        .set_modified(old)
        .unwrap();
    assert_eq!(
        run(&scratch, &scratch.host(Os::Linux), "claude", "work", None),
        Ok(Done::Already)
    );
    assert_eq!(read(&default), Some(claude("work")));
    std::fs::create_dir(&lock).unwrap();
    let error = run(&scratch, &scratch.host(Os::Linux), "claude", "home", None).unwrap_err();
    assert!(
        error.contains("is held"),
        "a fresh one is waited for, never taken: {error}"
    );
}

#[test]
fn claudes_write_lock_is_held_only_around_each_write() {
    let scratch = Scratch::new("write-lock");
    let host = scratch.host(Os::Linux);
    let default = scratch.root.join("home/.claude/.credentials.json");
    std::fs::create_dir_all(default.parent().unwrap()).unwrap();
    std::fs::write(&default, claude("default")).unwrap();
    let work = scratch.folder("claude", "work");
    std::fs::write(work.join(".credentials.json"), claude("work")).unwrap();
    let store = default_store(&host, "claude").unwrap();
    let held = lock_stores(&[&store], Stale::Wait).unwrap();
    assert!(
        scratch
            .root
            .join("home/.claude/.oauth_refresh.lock")
            .is_dir()
    );
    assert!(
        !scratch
            .root
            .join("home/.claude/.storage-write.lock")
            .exists(),
        "not taken with the others"
    );
    drop(held);
    assert_swapped(run(&scratch, &host, "claude", "work", Some("home")));
    assert!(
        !scratch
            .root
            .join("home/.claude/.storage-write.lock")
            .exists()
    );
}

/// agy's store and folders as an `add agy two` interrupted at `phase` left them, `agy@one` having
/// been agy's.
fn agy_interrupted(name: &str, phase: Phase) -> (Scratch, PathBuf, PathBuf) {
    let scratch = Scratch::new(name);
    let one = scratch.agents().join("agy/agy-one");
    let two = scratch.agents().join("agy/agy-two");
    for dir in [&one, &two] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for dir in [
        scratch.agents(),
        scratch.agents().join("agy"),
        one.clone(),
        two.clone(),
    ] {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(scratch.agents().join("agy/.default"), "one\n").unwrap();
    let journal = Journal {
        from: Some("one".to_owned()),
        to: "two".to_owned(),
        phase,
        before: Some(Secret(agy_token("one")).digest()),
        moving: None,
    };
    std::fs::write(
        scratch.agents().join("agy").join(JOURNAL),
        serde_json::to_string(&journal).unwrap(),
    )
    .unwrap();
    (scratch, one, two)
}

#[test]
fn each_stage_of_an_interrupted_add_agy_ends_with_every_sign_in_kept() {
    let host = |scratch: &Scratch| scratch.host(Os::Mac);
    // Before anything was saved: agy keeps agy@one's, and the new folder goes.
    let (scratch, one, two) = agy_interrupted("agy-begun", Phase::Begun);
    std::fs::write(scratch.keychain("gemini"), agy_token("one")).unwrap();
    assert_eq!(
        run(&scratch, &host(&scratch), "agy", "one", None),
        Ok(Done::Already)
    );
    assert_eq!(read(&scratch.keychain("gemini")), Some(agy_token("one")));
    assert!(!two.exists() && !one.join(AGY_SAVED).exists());
    drop(scratch);
    // Saved but agy's store not yet emptied: the copy goes.
    let (scratch, one, _two) = agy_interrupted("agy-saved", Phase::Saved);
    std::fs::write(scratch.keychain("gemini"), agy_token("one")).unwrap();
    std::fs::write(one.join(AGY_SAVED), agy_token("one")).unwrap();
    assert_eq!(
        run(&scratch, &host(&scratch), "agy", "one", None),
        Ok(Done::Already)
    );
    assert!(!one.join(AGY_SAVED).exists());
    assert_eq!(read(&scratch.keychain("gemini")), Some(agy_token("one")));
    drop(scratch);
    // Emptied, and agy never signed in: the saved one goes back.
    let (scratch, one, _two) = agy_interrupted("agy-emptied", Phase::Emptied);
    std::fs::write(one.join(AGY_SAVED), agy_token("one")).unwrap();
    assert_eq!(
        run(&scratch, &host(&scratch), "agy", "one", None),
        Ok(Done::Already)
    );
    assert_eq!(read(&scratch.keychain("gemini")), Some(agy_token("one")));
    assert!(!one.join(AGY_SAVED).exists());
    drop(scratch);
    // Signed in to the new account, whose folder was lost: it is made again, and its sign-in is
    // its own; the use asked for then moves agy@one's back.
    let (scratch, one, two) = agy_interrupted("agy-signed", Phase::Emptied);
    std::fs::remove_dir(&two).unwrap();
    std::fs::write(one.join(AGY_SAVED), agy_token("one")).unwrap();
    std::fs::write(scratch.keychain("gemini"), agy_token("two")).unwrap();
    assert_swapped(run(&scratch, &host(&scratch), "agy", "one", None));
    assert_eq!(read(&two.join(AGY_SAVED)), Some(agy_token("two")));
    assert_eq!(read(&scratch.keychain("gemini")), Some(agy_token("one")));
}

#[test]
fn an_add_agy_that_left_only_an_empty_folder_goes_on() {
    let scratch = Scratch::new("agy-resume");
    let host = scratch.host(Os::Mac);
    let one = scratch.agents().join("agy/agy-one");
    let two = scratch.agents().join("agy/agy-two");
    for dir in [&one, &two] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for dir in [
        scratch.agents(),
        scratch.agents().join("agy"),
        one.clone(),
        two.clone(),
    ] {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(scratch.agents().join("agy/.default"), "one").unwrap();
    let item = scratch.keychain("gemini");
    std::fs::write(&item, agy_token("one")).unwrap();
    let checks = Checks {
        idle: IDLE,
        processes: &none_running,
    };
    let signs_in = || {
        std::fs::write(&item, agy_token("two")).unwrap();
        Ok(true)
    };
    assert_eq!(
        add_agy(&scratch.env(), &host, "two", &checks, &signs_in),
        Ok(true)
    );
    assert_eq!(read(&one.join(AGY_SAVED)), Some(agy_token("one")));
    assert_eq!(
        read(&scratch.agents().join("agy/.default")).as_deref(),
        Some("two\n")
    );
}

#[test]
fn a_codex_store_an_administrator_or_a_symlink_moves_elsewhere_is_refused() {
    let scratch = Scratch::new("codex-managed");
    let host = scratch.host(Os::Linux);
    let codex = scratch.root.join("home/.codex");
    std::fs::create_dir_all(&codex).unwrap();
    std::fs::create_dir_all(scratch.root.join("etc/codex")).unwrap();
    assert!(default_store(&host, "codex").is_ok());
    std::fs::write(
        scratch.root.join("etc/codex/requirements.toml"),
        "cli_auth_credentials_store = \"keyring\"\n",
    )
    .unwrap();
    assert!(
        default_store(&host, "codex")
            .unwrap_err()
            .contains("requirements.toml")
    );
    std::fs::remove_file(scratch.root.join("etc/codex/requirements.toml")).unwrap();
    std::os::unix::fs::symlink(scratch.root.join("elsewhere.json"), codex.join("auth.json"))
        .unwrap();
    assert!(
        default_store(&host, "codex")
            .unwrap_err()
            .contains("is a symlink")
    );
}

#[test]
fn a_swap_interrupted_with_only_its_marker_left_to_write_is_completed() {
    let (scratch, default, work, home) = interrupted("cleared", Phase::Cleared);
    std::fs::write(&default, claude("work")).unwrap();
    std::fs::write(home.join(".credentials.json"), claude("default")).unwrap();
    let account = |email: &str| serde_json::json!({"emailAddress": email});
    std::fs::write(
        scratch.root.join("home/.claude.json"),
        serde_json::json!({"oauthAccount": account("me@x")}).to_string(),
    )
    .unwrap();
    std::fs::write(
        work.join(".claude.json"),
        serde_json::json!({"oauthAccount": account("work@x")}).to_string(),
    )
    .unwrap();
    let dir = scratch.agents().join("claude");
    assert!(
        in_progress("claude", Some(&dir)).is_some(),
        "no tick starts meanwhile"
    );
    assert_eq!(
        run(&scratch, &scratch.host(Os::Linux), "claude", "work", None),
        Ok(Done::Already)
    );
    assert_eq!(read(&dir.join(".default")).as_deref(), Some("work\n"));
    assert!(!dir.join(JOURNAL).exists());
    let named: Value =
        serde_json::from_str(&read(&scratch.root.join("home/.claude.json")).unwrap()).unwrap();
    assert_eq!(named["oauthAccount"], account("work@x"));
    assert_eq!(read(&default), Some(claude("work")));
    assert_eq!(
        read(&home.join(".credentials.json")),
        Some(claude("default"))
    );
}

#[test]
fn mcp_sign_ins_too_long_to_write_back_beside_the_targets_keep_it_from_moving() {
    let scratch = Scratch::new("long-rest");
    let host = scratch.host(Os::Mac);
    let work = scratch.folder("claude", "work");
    let item = scratch.keychain(&crate::khemoo::keychain_service(&work));
    let mut value: Value = serde_json::from_str(&claude("work")).unwrap();
    value["mcpOAuth"] = serde_json::json!({"server": {"accessToken": "m".repeat(4500)}});
    let value = value.to_string();
    std::fs::write(&item, &value).unwrap();
    std::fs::write(
        scratch.keychain("Claude Code-credentials"),
        claude("default"),
    )
    .unwrap();
    let error = run(&scratch, &host, "claude", "work", Some("home")).unwrap_err();
    assert!(error.contains("MCP and plugin sign-ins"), "{error}");
    assert_eq!(read(&item), Some(value));
    assert_eq!(
        read(&scratch.keychain("Claude Code-credentials")),
        Some(claude("default"))
    );
    assert!(!scratch.agents().join("claude").join(JOURNAL).exists());
}

#[test]
fn a_fetch_made_while_its_account_was_the_default_reads_its_folder_once_it_is_not() {
    use crate::usage::claude::Store;
    let scratch = Scratch::new("fetch-moved");
    let work = scratch.folder("claude", "work");
    std::fs::write(scratch.agents().join("claude/.default"), "work\n").unwrap();
    let chosen = claude_default_stores(&work).unwrap();
    assert_eq!(stores_now(&work, &chosen).unwrap(), chosen);
    std::fs::remove_file(scratch.agents().join("claude/.default")).unwrap();
    let now = stores_now(&work, &chosen).unwrap();
    assert_eq!(
        now.last(),
        Some(&Store::File(work.join(".credentials.json")))
    );
    let own = vec![Store::File(scratch.root.join("elsewhere.json"))];
    assert_eq!(
        stores_now(&work, &own).unwrap(),
        own,
        "a fetch's own stores are kept"
    );
}

#[test]
fn a_large_owners_config_is_switched_and_written_as_claude_code_writes_it() {
    let scratch = Scratch::new("big-config");
    let host = scratch.host(Os::Linux);
    let home = scratch.root.join("home");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::write(home.join(".claude/.credentials.json"), claude("default")).unwrap();
    let history = "h".repeat(3 << 20);
    let config = serde_json::json!({
        "oauthAccount": {"emailAddress": "me@x"},
        "projects": {"/work": {"history": history}},
    });
    std::fs::write(home.join(".claude.json"), config.to_string()).unwrap();
    let work = scratch.folder("claude", "work");
    std::fs::write(work.join(".credentials.json"), claude("work")).unwrap();
    std::fs::write(
        work.join(".claude.json"),
        serde_json::json!({"oauthAccount": {"emailAddress": "work@x"}}).to_string(),
    )
    .unwrap();
    assert_swapped(run(&scratch, &host, "claude", "work", Some("me")));
    let text = read(&home.join(".claude.json")).unwrap();
    assert!(
        text.starts_with("{\n  \""),
        "two-space indent: {}",
        &text[..20]
    );
    let written: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(written["oauthAccount"]["emailAddress"], "work@x");
    assert_eq!(written["projects"]["/work"]["history"], history.as_str());
}

#[test]
fn a_swap_lock_that_is_no_regular_file_is_refused_on_opening() {
    let scratch = Scratch::new("lock-kind");
    scratch.folder("claude", "work");
    let dir = scratch.agents().join("claude");
    let made = std::process::Command::new("mkfifo")
        .arg(dir.join(SWAP_LOCK))
        .status()
        .unwrap();
    assert!(made.success());
    let error = swap_lock_file(&dir).unwrap_err();
    assert!(error.ends_with("is not a regular file"), "{error}");
}
