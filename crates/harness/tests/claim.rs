//! The tick-side tools run as the built binary, on every OS: this test process is recorded as a
//! slot's tick, so each command it starts runs under that tick, as an agent's tool shell does.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const HARNESS: &str = env!("CARGO_BIN_EXE_harness");

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("claim-it-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("state/locks")).unwrap();
        Self(dir)
    }

    fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    /// Records this process as slot 1's tick, as the runner records the agent it starts.
    fn record_self(&self) {
        let identity = harness(&self.0, &["identity", &std::process::id().to_string()]);
        assert!(identity.status.success(), "{identity:?}");
        let line = format!(
            "{} {} claude m work\n",
            std::process::id(),
            String::from_utf8_lossy(&identity.stdout).trim()
        );
        std::fs::write(self.state().join("locks/slot1.tick"), line).unwrap();
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn harness(home: &Path, args: &[&str]) -> Output {
    Command::new(HARNESS)
        .args(args)
        .env("HARNESS_HOME", home)
        .env("HARNESS_STATE", home.join("state"))
        .env_remove("HARNESS_ENV")
        .env_remove("HARNESS_INSTANCE_DIR")
        .env_remove("FLEET_SESSION_TICK")
        .env_remove("HARNESS_SUPERVISOR")
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

#[test]
fn a_tick_claims_holds_and_releases_an_issue() {
    let scratch = Scratch::new("claim");
    scratch.record_self();
    let me = std::process::id().to_string();
    assert_eq!(stdout(&harness(&scratch.0, &["tick-pid"])), me);
    let acquired = harness(&scratch.0, &["claim", "acquire", "7"]);
    assert_eq!(stdout(&acquired), "ACQUIRED");
    let record = std::fs::read_to_string(scratch.state().join("locks/claim.7")).unwrap();
    assert!(record.starts_with(&format!("7 {me} ")), "{record}");
    let status = stdout(&harness(&scratch.0, &["claim", "status", "7"]));
    assert!(status.starts_with(&format!("HELD 7 {me} ")), "{status}");
    assert_eq!(
        stdout(&harness(&scratch.0, &["claim", "release", "7"])),
        "RELEASED"
    );
    assert_eq!(
        stdout(&harness(&scratch.0, &["claim", "status", "7"])),
        "free"
    );
}

/// A process that runs for half a minute, unless killed.
fn sleeper() -> std::process::Child {
    let mut command = if cfg!(windows) {
        let mut ping = Command::new("ping");
        ping.args(["-n", "30", "127.0.0.1"]);
        ping
    } else {
        let mut sleep = Command::new("sleep");
        sleep.arg("30");
        sleep
    };
    command.stdout(std::process::Stdio::null()).spawn().unwrap()
}

#[test]
fn a_live_holder_keeps_its_issue_and_a_dead_ones_is_taken() {
    let scratch = Scratch::new("busy");
    scratch.record_self();
    let mut holder = sleeper();
    let record = format!("8 {} 2026-09-28T00:00:00Z", holder.id());
    std::fs::write(scratch.state().join("locks/claim.8"), format!("{record}\n")).unwrap();
    let busy = harness(&scratch.0, &["claim", "acquire", "8"]);
    let held = stdout(&harness(&scratch.0, &["claim", "status", "8"]));
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert_eq!(busy.status.code(), Some(1));
    assert_eq!(stdout(&busy), format!("BUSY {record}"));
    assert_eq!(held, format!("HELD {record}"));
    assert_eq!(
        stdout(&harness(&scratch.0, &["claim", "status", "8"])),
        format!("ORPHAN {record}")
    );
    assert_eq!(
        stdout(&harness(&scratch.0, &["claim", "acquire", "8"])),
        "ACQUIRED"
    );
}

#[test]
fn a_process_no_slot_file_records_takes_nothing() {
    let scratch = Scratch::new("none");
    let refused = harness(&scratch.0, &["claim", "acquire", "7"]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&refused.stderr).starts_with("ERROR: no tick"));
    assert!(!scratch.state().join("locks/claim.7").exists());
    let refused = harness(&scratch.0, &["merge-lock", "acquire", "7"]);
    assert_eq!(refused.status.code(), Some(2));
    assert!(!scratch.state().join("locks/merge.lock").exists());
    assert_eq!(harness(&scratch.0, &["tick-pid"]).status.code(), Some(1));
}

#[test]
fn the_merge_lock_is_one_ticks_at_a_time() {
    let scratch = Scratch::new("merge");
    scratch.record_self();
    assert_eq!(
        stdout(&harness(&scratch.0, &["merge-lock", "acquire", "5"])),
        "ACQUIRED"
    );
    let status = stdout(&harness(&scratch.0, &["merge-lock", "status"]));
    assert!(
        status.starts_with(&format!("HELD 5 {} ", std::process::id())),
        "{status}"
    );
    for bad in ["", "7 1", "-1", "7x"] {
        let refused = harness(&scratch.0, &["merge-lock", "acquire", bad]);
        assert_eq!(refused.status.code(), Some(2), "{bad:?}");
    }
    assert_eq!(
        stdout(&harness(&scratch.0, &["merge-lock", "release"])),
        "RELEASED"
    );
    assert_eq!(
        stdout(&harness(&scratch.0, &["merge-lock", "release"])),
        "NOT-HOLDER"
    );
}
