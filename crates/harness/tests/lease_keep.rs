//! `harness lease keep`, the keeper a leased command runs under: it takes the command's whole
//! group down once the renewer that started it is gone, on every system it runs on.
#![cfg(unix)]

use std::os::unix::process::CommandExt as _;
use std::process::Command;
use std::time::{Duration, Instant};

fn alive(pid: i32) -> bool {
    rustix::process::Pid::from_raw(pid)
        .is_some_and(|p| rustix::process::test_kill_process(p).is_ok())
}

fn wait_for(path: &std::path::Path) -> i32 {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse()
        {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_command_dies_with_the_renewer_that_started_it() {
    let dir = std::env::temp_dir().join(format!("keep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // A stand-in renewer: it starts the keeper in a group of its own (`set -m`), as the
    // renewer does, then waits.
    let script = r#"
        set -m
        touch go
        "$KEEP" lease keep --parent $$ --go "$PWD/go" -- sh -c 'echo $$ > cmd.pid; trap "" TERM; exec sleep 60' &
        echo $! > keeper.pid
        exec sleep 60
    "#;
    let mut renewer = Command::new("/bin/sh")
        .args(["-c", script])
        .env("KEEP", env!("CARGO_BIN_EXE_harness"))
        .current_dir(&dir)
        .process_group(0)
        .spawn()
        .unwrap();
    let cmd = wait_for(&dir.join("cmd.pid"));
    let keeper = wait_for(&dir.join("keeper.pid"));
    assert!(alive(cmd) && alive(keeper));
    // A TERM to the group does not end the keeper's watch.
    let group = rustix::process::Pid::from_raw(keeper).unwrap();
    let _ = rustix::process::kill_process_group(group, rustix::process::Signal::TERM);
    std::thread::sleep(Duration::from_millis(300));
    assert!(alive(keeper), "the keeper caught TERM");
    renewer.kill().unwrap();
    renewer.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while (alive(cmd) || alive(keeper)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!alive(cmd), "the command, which ignores TERM, was killed");
    assert!(!alive(keeper));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_keeper_passes_the_command_s_exit_on() {
    let go = std::env::temp_dir().join(format!("keep-go-{}", std::process::id()));
    std::fs::write(&go, b"").unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_harness"))
        .args(["lease", "keep", "--parent"])
        .arg(std::process::id().to_string())
        .arg("--go")
        .arg(&go)
        .args(["--", "/bin/sh", "-c", "exit 7"])
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(7));
    assert!(!go.exists(), "the keeper takes its go file");
}

#[test]
fn the_command_waits_for_its_go_file() {
    let dir = std::env::temp_dir().join(format!("keep-wait-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut keeper = Command::new(env!("CARGO_BIN_EXE_harness"))
        .args(["lease", "keep", "--parent"])
        .arg(std::process::id().to_string())
        .arg("--go")
        .arg(dir.join("go"))
        .args(["--", "/bin/sh", "-c", "touch ran"])
        .current_dir(&dir)
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(!dir.join("ran").exists(), "no command before the go file");
    std::fs::write(dir.join("go"), b"").unwrap();
    assert!(keeper.wait().unwrap().success());
    assert!(dir.join("ran").exists());
    let _ = std::fs::remove_dir_all(&dir);
}
