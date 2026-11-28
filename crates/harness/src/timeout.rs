//! `harness timeout`: GNU `timeout`'s contract, for a host that has neither `timeout` nor
//! `gtimeout` (lib/instance.sh's `with_timeout` reaches for it then).
//!
//! As GNU's does, it leads a process group of its own and runs the command in it, so whatever
//! stops the group stops the command too. At the limit the group gets TERM, and with `-k` KILL that
//! long after, which ends this command as well; TERM, INT, HUP and QUIT sent to this process are
//! passed on to the group and arm `-k` the same way. Each signal is passed on once, since this
//! process is in the group it signals. The exit status is the command's, 128 plus the signal that
//! ended it, 124 when it ran out of time, 137 when KILL ended it, 125 when this command failed, 126
//! when the command could not run and 127 when it was not found.

use std::os::unix::process::ExitStatusExt;
use std::process::{Child, Command, ExitCode};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};
use tokio::signal::unix::{SignalKind, signal};

/// How often the command is looked at.
const POLL: Duration = Duration::from_millis(20);

#[derive(clap::Args)]
pub struct Args {
    /// Send KILL this long after TERM, if the command still runs.
    #[arg(short = 'k', long = "kill-after", value_parser = duration)]
    kill_after: Option<Duration>,
    /// How long the command may run: a number of seconds, or with a suffix s, m, h or d; 0 for
    /// no limit.
    #[arg(value_parser = duration)]
    limit: Duration,
    /// The command and its arguments.
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

fn duration(text: &str) -> Result<Duration, String> {
    let (number, scale) = match text.char_indices().last() {
        Some((at, 's')) => (&text[..at], 1.0),
        Some((at, 'm')) => (&text[..at], 60.0),
        Some((at, 'h')) => (&text[..at], 3600.0),
        Some((at, 'd')) => (&text[..at], 86_400.0),
        _ => (text, 1.0),
    };
    number
        .parse::<f64>()
        .ok()
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .and_then(|seconds| Duration::try_from_secs_f64(seconds * scale).ok())
        .ok_or_else(|| format!("'{text}' is not a duration"))
}

/// The signals passed on to the group, each listened for before the command starts.
struct Forward {
    term: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
    quit: tokio::signal::unix::Signal,
}

impl Forward {
    fn listen() -> std::io::Result<Self> {
        Ok(Self {
            term: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
            hangup: signal(SignalKind::hangup())?,
            quit: signal(SignalKind::quit())?,
        })
    }
}

pub fn run(args: &Args) -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("harness timeout: {error}");
            return ExitCode::from(125);
        }
    };
    let _entered = runtime.enter();
    let forward = match Forward::listen() {
        Ok(forward) => forward,
        Err(error) => {
            eprintln!("harness timeout: {error}");
            return ExitCode::from(125);
        }
    };
    // A session leader, as the supervisor's budget runs, already leads its group.
    let _ = rustix::process::setpgid(None, None);
    let group = rustix::process::getpgrp();
    let mut child = match Command::new(&args.command[0])
        .args(&args.command[1..])
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            eprintln!("harness timeout: {}: {error}", args.command[0]);
            return ExitCode::from(if error.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            });
        }
    };
    let code = runtime.block_on(supervise(
        &mut child,
        group,
        forward,
        args.limit,
        args.kill_after,
    ));
    match code {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("harness timeout: {error}");
            let _ = child.kill();
            let _ = child.wait();
            ExitCode::from(125)
        }
    }
}

/// Waits for the command, ending `group` at the limit; the command's exit status as this command
/// passes it on.
async fn supervise(
    child: &mut Child,
    group: Pid,
    mut forward: Forward,
    limit: Duration,
    kill_after: Option<Duration>,
) -> std::io::Result<u8> {
    let started = Instant::now();
    let mut timed_out = false;
    let mut kill_at: Option<Instant> = None;
    let mut sent: Vec<Signal> = Vec::new();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(match (timed_out, status.code(), status.signal()) {
                (true, _, _) => 124,
                (false, Some(code), _) => u8::try_from(code).unwrap_or(1),
                (false, None, Some(signal)) => u8::try_from(128 + signal).unwrap_or(1),
                (false, None, None) => 1,
            });
        }
        let now = Instant::now();
        let mut pass_on = None;
        if !timed_out && !limit.is_zero() && now.duration_since(started) >= limit {
            timed_out = true;
            pass_on = Some(Signal::TERM);
        } else if kill_at.is_some_and(|at| now >= at) {
            let _ = kill_process_group(group, Signal::KILL);
            child.wait()?;
            return Ok(137);
        } else {
            tokio::select! {
                () = tokio::time::sleep(POLL) => {}
                _ = forward.term.recv() => pass_on = Some(Signal::TERM),
                _ = forward.interrupt.recv() => pass_on = Some(Signal::INT),
                _ = forward.hangup.recv() => pass_on = Some(Signal::HUP),
                _ = forward.quit.recv() => pass_on = Some(Signal::QUIT),
            }
        }
        if let Some(signal) = pass_on
            && !sent.contains(&signal)
        {
            sent.push(signal);
            let _ = kill_process_group(group, signal);
            if kill_at.is_none() {
                kill_at = kill_after.and_then(|after| now.checked_add(after));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::CommandExt;

    use super::*;

    #[test]
    fn durations_take_gnu_suffixes() {
        assert_eq!(duration("5"), Ok(Duration::from_secs(5)));
        assert_eq!(duration("1.5"), Ok(Duration::from_millis(1500)));
        assert_eq!(duration("2m"), Ok(Duration::from_secs(120)));
        assert_eq!(duration("1h"), Ok(Duration::from_secs(3600)));
        assert_eq!(duration("1d"), Ok(Duration::from_secs(86_400)));
        assert_eq!(duration("0"), Ok(Duration::ZERO));
        for bad in ["", "x", "-1", "5x", "inf", "NaN"] {
            assert!(duration(bad).is_err(), "{bad}");
        }
    }

    /// `script` under `supervise`, in a group of its own so the test process is never signalled.
    fn supervised(script: &str, limit: Duration, kill_after: Option<Duration>) -> (u8, Pid) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _entered = runtime.enter();
        let forward = Forward::listen().unwrap();
        let mut child = Command::new("sh")
            .args(["-c", script])
            .process_group(0)
            .spawn()
            .unwrap();
        let group = Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
        let code = runtime
            .block_on(supervise(&mut child, group, forward, limit, kill_after))
            .unwrap();
        (code, group)
    }

    #[test]
    fn a_quick_command_passes_its_status() {
        assert_eq!(supervised("exit 3", Duration::from_secs(5), None).0, 3);
        assert_eq!(
            supervised("kill -USR1 $$", Duration::from_secs(5), None).0,
            128 + u8::try_from(Signal::USR1.as_raw()).unwrap()
        );
    }

    #[test]
    fn a_slow_command_ends_at_the_limit_with_its_group() {
        let started = Instant::now();
        let (code, group) = supervised(
            "sleep 30 & sleep 30; wait",
            Duration::from_millis(200),
            None,
        );
        assert_eq!(code, 124);
        assert!(started.elapsed() < Duration::from_secs(10));
        let gone = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            rustix::process::test_kill_process_group(group).is_err()
        });
        assert!(gone, "the background sleep ended with the group");
    }

    #[test]
    fn a_command_that_ignores_term_is_killed_after_k() {
        let (code, _) = supervised(
            "trap '' TERM; sleep 30",
            Duration::from_millis(100),
            Some(Duration::from_millis(200)),
        );
        assert_eq!(code, 137);
    }
}
