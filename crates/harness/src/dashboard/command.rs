//! Runs the dashboard's external commands: always an argv, never through a shell, stdin closed or
//! fed a given input, with a timeout and a bound on the output kept.
//!
//! Each command runs in a group of its own, a process group on Unix and a Job Object on Windows,
//! so a timeout, an output past its bound or the caller's cancelling stops whatever it started too,
//! and a grandchild holding its pipes open cannot hang the read. On Windows closing the job ends
//! what is left in it once the command has ended, too.

use std::io::{self, Read, Write as _};
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use super::text::{basename, float_repr};

/// The most stdout a command may print before it is stopped.
pub const MAX_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
/// How much of the end of stderr is kept, for an error message.
const STDERR_TAIL_BYTES: usize = 4096;
/// How long an ended or stopped command's pipes may stay open before what holds them is stopped
/// and the read gives up.
const DRAIN_GRACE: Duration = Duration::from_secs(1);
/// How often a drain looks for a cancel.
const DRAIN_POLL: Duration = Duration::from_millis(50);

/// A finished command: its exit status (a signal reads as its negative number), stdout, and the
/// end of stderr.
pub struct Output {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn success(&self) -> bool {
        self.status == 0
    }
}

/// Why a command gave no output.
#[derive(Debug)]
pub enum RunError {
    /// It could not start.
    Spawn { program: String, error: io::Error },
    /// It ran past its timeout.
    Timeout { program: String, timeout: Duration },
    /// Its stdout passed the bound.
    TooLarge(usize),
    /// The caller cancelled it.
    Cancelled,
}

impl std::fmt::Display for RunError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn { program, error } => {
                let kind = match error.kind() {
                    io::ErrorKind::NotFound => "FileNotFoundError",
                    io::ErrorKind::PermissionDenied => "PermissionError",
                    _ => "OSError",
                };
                write!(formatter, "{kind}: {error}: '{program}'")
            }
            Self::Timeout { program, timeout } => write!(
                formatter,
                "TimeoutExpired: Command '{program}' timed out after {} seconds",
                float_repr(timeout.as_secs_f64())
            ),
            Self::TooLarge(bound) => write!(formatter, "RuntimeError: output passed {bound} bytes"),
            Self::Cancelled => write!(formatter, "Cancelled"),
        }
    }
}

/// The environment a command gets.
pub enum Environment {
    /// The dashboard's own, with these set on top.
    Inherit(Vec<(String, String)>),
    /// Exactly these variables.
    Exactly(Vec<(String, String)>),
}

/// The command and what it starts: on Unix the process group it leads, on Windows the Job Object
/// it was put in as soon as it started. Anything it started in that moment before is not in it.
struct Group {
    #[cfg(unix)]
    leader: Option<rustix::process::Pid>,
    #[cfg(windows)]
    tree: fleet_win::job::Tree,
}

impl Group {
    #[cfg(unix)]
    #[allow(clippy::unnecessary_wraps)]
    fn of(child: &Child) -> io::Result<Self> {
        Ok(Self {
            leader: i32::try_from(child.id())
                .ok()
                .and_then(rustix::process::Pid::from_raw),
        })
    }

    #[cfg(windows)]
    fn of(child: &Child) -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        Ok(Self {
            tree: fleet_win::job::Tree::adopt(child.as_raw_handle(), child.id())?,
        })
    }

    /// Kills every process of the group. On Unix it must run while the command is unreaped, so
    /// the group id is still its.
    fn kill(&self) {
        #[cfg(unix)]
        if let Some(leader) = self.leader {
            rustix::process::kill_process_group(leader, rustix::process::Signal::KILL).ok();
        }
        #[cfg(windows)]
        self.tree.end();
    }

    fn stop(&self, child: &mut Child) {
        self.kill();
        child.kill().ok();
        child.wait().ok();
    }
}

fn read_capped(mut pipe: impl Read, limit: usize, overflowed: &AtomicBool) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut chunk = vec![0u8; 65536];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => return kept,
            Ok(count) => {
                kept.extend_from_slice(&chunk[..count]);
                if kept.len() > limit {
                    overflowed.store(true, Ordering::SeqCst);
                    return kept;
                }
            }
        }
    }
}

fn read_tail(mut pipe: impl Read) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut chunk = vec![0u8; 65536];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => return kept,
            Ok(count) => {
                kept.extend_from_slice(&chunk[..count]);
                if kept.len() > STDERR_TAIL_BYTES {
                    kept.drain(..kept.len() - STDERR_TAIL_BYTES);
                }
            }
        }
    }
}

/// Runs `argv` and waits at most `timeout` for it and its output.
pub fn run(
    argv: &[String],
    environment: Environment,
    timeout: Duration,
    max_stdout: usize,
) -> Result<Output, RunError> {
    run_in(argv, environment, Options::default(), timeout, max_stdout)
}

/// What [`run_in`] runs besides the argv and its environment.
#[derive(Default)]
pub struct Options<'a> {
    /// The folder it runs in; the caller's unless given.
    pub cwd: Option<&'a Path>,
    /// Written to its stdin, which is then closed; stdin is closed at once unless given.
    pub input: Option<Vec<u8>>,
    /// Once set, the command and its group are stopped and [`RunError::Cancelled`] returned.
    pub cancel: Option<&'a AtomicBool>,
    /// Stops the command's group once this process is gone, however it ended ([`watch`]).
    pub watchdog: bool,
}

/// Polls process `caller` from inside the command's process group, which it joins, and kills the
/// group once `caller` is gone: a caller killed outright (SIGKILL) would otherwise leave the
/// command running, in a group no terminal signal reaches. Linux's parent-death signal would do it
/// without a poll, but is set only between fork and exec, which needs unsafe code. A pid reused
/// within the poll's second keeps it waiting. On Windows the Job Object does this itself: it is
/// closed, and ends what it holds, when this process ends.
#[cfg(unix)]
fn watch(caller: u32, child: &Child) {
    const WATCH: &str =
        "while kill -0 \"$1\" 2>/dev/null; do sleep 1; done; kill -s KILL -- \"-$2\"";
    let Ok(leader) = i32::try_from(child.id()) else {
        return;
    };
    // A leader that has ended takes its group with it: then there is nothing to join or watch.
    let _ = watchdog(WATCH, caller, leader).spawn();
}

/// `script` run by `/bin/sh` in the group `leader` leads, with `caller` and `leader` for `$1` and
/// `$2`. It runs with no variable but a fixed `PATH`: the caller's environment, which may set
/// `ENV`, `BASH_ENV` or a `PATH` of its choosing, is no shell's to read.
#[cfg(unix)]
fn watchdog(script: &str, caller: u32, leader: i32) -> std::process::Command {
    use std::os::unix::process::CommandExt;
    let mut command = std::process::Command::new("/bin/sh");
    command
        .args(["-c", script, "watchdog"])
        .arg(caller.to_string())
        .arg(leader.to_string())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(leader);
    command
}

/// [`run`] with [`Options`].
pub fn run_in(
    argv: &[String],
    environment: Environment,
    options: Options,
    timeout: Duration,
    max_stdout: usize,
) -> Result<Output, RunError> {
    let Options {
        cwd,
        input,
        cancel,
        watchdog,
    } = options;
    let program = argv.first().map(String::as_str).unwrap_or_default();
    let name = basename(program).to_owned();
    if program.is_empty() {
        return Err(RunError::Spawn {
            program: name,
            error: io::Error::from(io::ErrorKind::NotFound),
        });
    }
    let mut command = std::process::Command::new(program);
    command
        .args(&argv[1..])
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    match environment {
        Environment::Inherit(extra) => {
            command.envs(extra);
        }
        Environment::Exactly(variables) => {
            command.env_clear().envs(variables);
        }
    }
    let deadline = Instant::now() + timeout;
    let mut child = command.spawn().map_err(|error| RunError::Spawn {
        program: name.clone(),
        error,
    })?;
    // A command that could not be put in a group of its own is not run: its descendants could not
    // be stopped.
    let group = match Group::of(&child) {
        Ok(group) => group,
        Err(error) => {
            child.kill().ok();
            child.wait().ok();
            return Err(RunError::Spawn {
                program: name,
                error,
            });
        }
    };
    #[cfg(unix)]
    if watchdog {
        watch(std::process::id(), &child);
    }
    #[cfg(windows)]
    let _ = watchdog;
    // Written from a thread of its own: a command that prints before it reads would otherwise fill
    // its stdout pipe while this waits on its stdin. Once the command ends, the write fails and the
    // thread ends with it.
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        thread::spawn(move || stdin.write_all(&input).ok());
    }
    let overflowed = Arc::new(AtomicBool::new(false));
    let (stdout_sender, stdout_receiver) = mpsc::channel();
    let (stderr_sender, stderr_receiver) = mpsc::channel();
    if let Some(stdout) = child.stdout.take() {
        let overflowed = Arc::clone(&overflowed);
        thread::spawn(move || {
            stdout_sender
                .send(read_capped(stdout, max_stdout, &overflowed))
                .ok()
        });
    }
    if let Some(stderr) = child.stderr.take() {
        thread::spawn(move || stderr_sender.send(read_tail(stderr)).ok());
    }
    let status = loop {
        if overflowed.load(Ordering::SeqCst) {
            group.stop(&mut child);
            return Err(RunError::TooLarge(max_stdout));
        }
        if cancel.is_some_and(|cancel| cancel.load(Ordering::SeqCst)) {
            group.stop(&mut child);
            return Err(RunError::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => {
                group.stop(&mut child);
                return Err(RunError::Spawn {
                    program: name,
                    error,
                });
            }
        }
        if Instant::now() >= deadline {
            group.stop(&mut child);
            return Err(RunError::Timeout {
                program: name,
                timeout,
            });
        }
        thread::sleep(Duration::from_millis(5));
    };
    // Once the command has ended, what it started gets a moment to finish its output; one still
    // holding a pipe after that is stopped with the group, and the output read so far kept. While
    // it holds one, its group still exists, so the group's id cannot have been reused.
    let cancelled = || cancel.is_some_and(|cancel| cancel.load(Ordering::SeqCst));
    let mut stragglers = false;
    let mut receive = |receiver: &mpsc::Receiver<Vec<u8>>| {
        let until = Instant::now() + DRAIN_GRACE;
        loop {
            match receiver.recv_timeout(DRAIN_POLL) {
                Ok(bytes) => return bytes,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Vec::new(),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if Instant::now() >= until || cancelled() {
                break;
            }
        }
        if !stragglers {
            stragglers = true;
            group.kill();
        }
        receiver.recv_timeout(DRAIN_GRACE).unwrap_or_default()
    };
    let stdout = receive(&stdout_receiver);
    if overflowed.load(Ordering::SeqCst) {
        return Err(RunError::TooLarge(max_stdout));
    }
    let stderr = receive(&stderr_receiver);
    if cancelled() {
        return Err(RunError::Cancelled);
    }
    #[cfg(unix)]
    let code = status.code().unwrap_or_else(|| {
        use std::os::unix::process::ExitStatusExt;
        -status.signal().unwrap_or(0)
    });
    #[cfg(not(unix))]
    let code = status.code().unwrap_or(-1);
    Ok(Output {
        status: code,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn output_and_status_come_back() {
        let output = run(
            &argv(&["sh", "-c", "echo out; echo err >&2; exit 3"]),
            Environment::Inherit(vec![]),
            Duration::from_secs(10),
            1024,
        );
        let output = output.expect("runs");
        assert_eq!(
            (
                output.status,
                output.stdout.as_str(),
                output.stderr.as_str()
            ),
            (3, "out\n", "err\n")
        );
    }

    #[test]
    fn a_hang_stops_at_the_timeout_and_takes_its_children() {
        let started = Instant::now();
        let result = run(
            &argv(&["sh", "-c", "sleep 30 & sleep 30"]),
            Environment::Inherit(vec![]),
            Duration::from_millis(300),
            1024,
        );
        assert!(matches!(result, Err(RunError::Timeout { .. })));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn what_outlives_the_command_is_stopped_after_a_grace_and_the_output_kept() {
        let dir = std::env::temp_dir().join(format!("command-drain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let started = Instant::now();
        let output = run_in(
            &argv(&["sh", "-c", "echo out; sleep 60 & echo $! > child"]),
            Environment::Inherit(vec![]),
            Options {
                cwd: Some(&dir),
                ..Options::default()
            },
            Duration::from_secs(60),
            1024,
        )
        .expect("the output is kept");
        assert_eq!((output.status, output.stdout.as_str()), (0, "out\n"));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        let pid: u32 = std::fs::read_to_string(dir.join("child"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = (0..100).any(|_| {
            thread::sleep(Duration::from_millis(20));
            !crate::process::alive(pid)
        });
        assert!(gone, "the sleep {pid} holding the pipe was stopped");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn output_past_the_bound_stops_the_command() {
        let started = Instant::now();
        let result = run(
            &argv(&["yes"]),
            Environment::Inherit(vec![]),
            Duration::from_secs(20),
            100_000,
        );
        assert!(matches!(result, Err(RunError::TooLarge(100_000))));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_input_reaches_stdin_in_the_directory_given() {
        let dir = std::env::temp_dir();
        let output = run_in(
            &argv(&["sh", "-c", "pwd; cat"]),
            Environment::Inherit(vec![]),
            Options {
                cwd: Some(&dir),
                input: Some(b"the task\n".to_vec()),
                cancel: None,
                watchdog: false,
            },
            Duration::from_secs(10),
            1024,
        )
        .expect("runs");
        let here = dir.canonicalize().unwrap();
        assert_eq!(output.stdout, format!("{}\nthe task\n", here.display()));
    }

    #[test]
    fn cancelling_stops_the_command_and_what_it_started() {
        let dir = std::env::temp_dir().join(format!("command-cancel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("child");
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        let result = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(300));
                cancel.store(true, Ordering::SeqCst);
            });
            run_in(
                &argv(&["sh", "-c", "sleep 60 & echo $! > child; wait"]),
                Environment::Inherit(vec![]),
                Options {
                    cwd: Some(&dir),
                    input: None,
                    cancel: Some(&cancel),
                    watchdog: false,
                },
                Duration::from_secs(60),
                1024,
            )
        });
        assert!(matches!(result, Err(RunError::Cancelled)));
        assert!(started.elapsed() < Duration::from_secs(10));
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = (0..100).any(|_| {
            thread::sleep(Duration::from_millis(20));
            !crate::process::alive(pid)
        });
        assert!(gone, "the command's own child {pid} was stopped with it");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_watchdog_stops_the_group_once_its_caller_is_gone() {
        use std::os::unix::process::CommandExt;
        let dir = std::env::temp_dir().join(format!("command-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A caller killed outright, stood for by a sleep, which this test kills.
        let mut agent = std::process::Command::new("sh")
            .args(["-c", "sleep 60 & echo $! > child; wait"])
            .current_dir(&dir)
            .process_group(0)
            .spawn()
            .unwrap();
        let mut caller = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        watch(caller.id(), &agent);
        while !dir.join("child").exists() {
            thread::sleep(Duration::from_millis(20));
        }
        caller.kill().unwrap();
        caller.wait().unwrap();
        let started = Instant::now();
        let status = agent.wait().unwrap();
        assert!(status.code().is_none(), "killed, not ended: {status:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
        let pid: u32 = std::fs::read_to_string(dir.join("child"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = (0..100).any(|_| {
            thread::sleep(Duration::from_millis(20));
            !crate::process::alive(pid)
        });
        assert!(gone, "the group's other process {pid} was stopped too");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_watchdog_runs_with_a_fixed_path_and_nothing_else() {
        use std::os::unix::process::CommandExt;
        let dir = std::env::temp_dir().join(format!("command-watch-env-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut leader = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let seen = dir.join("env");
        let script = format!("env > '{}'", seen.display());
        let status = watchdog(&script, 1, i32::try_from(leader.id()).unwrap())
            .status()
            .unwrap();
        leader.kill().unwrap();
        leader.wait().unwrap();
        assert!(status.success());
        let env = std::fs::read_to_string(&seen).unwrap();
        assert!(
            env.lines().any(|line| line == "PATH=/usr/bin:/bin"),
            "{env}"
        );
        assert!(!env.lines().any(|line| line.starts_with("HOME=")), "{env}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_program_is_a_spawn_error() {
        let result = run(
            &argv(&["/nonexistent/program"]),
            Environment::Exactly(vec![]),
            Duration::from_secs(1),
            10,
        );
        assert!(result.is_err_and(|error| error.to_string().starts_with("FileNotFoundError")));
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn a_timeout_ends_what_the_command_started_too() {
        let dir = std::env::temp_dir().join(format!("command-job-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // The second cmd starts a second in, once the first is in its Job Object, and would write
        // late.txt three seconds after that unless ended with it.
        std::fs::write(
            dir.join("tree.cmd"),
            "@echo off\r\nping -n 2 127.0.0.1 >NUL\r\nstart \"\" /b cmd /d /c \"ping -n 4 127.0.0.1 >NUL & echo late> late.txt\"\r\nping -n 60 127.0.0.1 >NUL\r\n",
        )
        .unwrap();
        let argv: Vec<String> = ["cmd.exe", "/d", "/c", "tree.cmd"]
            .iter()
            .map(|word| (*word).to_owned())
            .collect();
        let result = run_in(
            &argv,
            Environment::Inherit(vec![]),
            Options {
                cwd: Some(&dir),
                input: None,
                cancel: None,
                watchdog: false,
            },
            Duration::from_secs(3),
            1024,
        );
        assert!(matches!(result, Err(RunError::Timeout { .. })));
        thread::sleep(Duration::from_secs(6));
        assert!(
            !dir.join("late.txt").exists(),
            "the grandchild outlived the job"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
