//! `harness timeout`: GNU `timeout`'s contract, for a host that has neither `timeout` nor
//! `gtimeout` (lib/instance.sh's `with_timeout` reaches for it then).
//!
//! The command runs in a process group of its own. At the limit the group gets TERM, and with
//! `-k` KILL that long after; TERM, INT, HUP and QUIT sent to this process are passed on to the
//! group. The exit status is the command's, 128 plus the signal that ended it, 124 when it ran
//! out of time, 137 when KILL ended it, 125 when this command failed, 126 when the command could
//! not run and 127 when it was not found.

use std::os::unix::process::{CommandExt, ExitStatusExt};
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

pub fn run(args: &Args) -> ExitCode {
    let mut child = match Command::new(&args.command[0])
        .args(&args.command[1..])
        .process_group(0)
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
    match supervise(&mut child, args.limit, args.kill_after) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("harness timeout: {error}");
            group_signal(&child, Signal::KILL);
            let _ = child.wait();
            ExitCode::from(125)
        }
    }
}

fn group_signal(child: &Child, signal: Signal) {
    if let Some(group) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) {
        let _ = kill_process_group(group, signal);
    }
}

/// Waits for the command, ending it at the limit; its exit status as this command passes it on.
fn supervise(
    child: &mut Child,
    limit: Duration,
    kill_after: Option<Duration>,
) -> std::io::Result<u8> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let mut term = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut hangup = signal(SignalKind::hangup())?;
        let mut quit = signal(SignalKind::quit())?;
        let started = Instant::now();
        let mut timed_out = false;
        let mut kill_at: Option<Instant> = None;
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
            if !timed_out && !limit.is_zero() && now.duration_since(started) >= limit {
                timed_out = true;
                group_signal(child, Signal::TERM);
                kill_at = kill_after.and_then(|after| now.checked_add(after));
            } else if kill_at.is_some_and(|at| now >= at) {
                group_signal(child, Signal::KILL);
                child.wait()?;
                return Ok(137);
            }
            tokio::select! {
                () = tokio::time::sleep(POLL) => {}
                _ = term.recv() => group_signal(child, Signal::TERM),
                _ = interrupt.recv() => group_signal(child, Signal::INT),
                _ = hangup.recv() => group_signal(child, Signal::HUP),
                _ = quit.recv() => group_signal(child, Signal::QUIT),
            }
        }
    })
}

#[cfg(test)]
mod tests {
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

    fn sh(script: &str) -> Child {
        Command::new("sh")
            .args(["-c", script])
            .process_group(0)
            .spawn()
            .unwrap()
    }

    #[test]
    fn a_quick_command_passes_its_status() {
        assert_eq!(
            supervise(&mut sh("exit 3"), Duration::from_secs(5), None).unwrap(),
            3
        );
        assert_eq!(
            supervise(&mut sh("kill -USR1 $$"), Duration::from_secs(5), None).unwrap(),
            128 + u8::try_from(Signal::USR1.as_raw()).unwrap()
        );
    }

    #[test]
    fn a_slow_command_ends_at_the_limit_with_its_group() {
        let started = Instant::now();
        let mut child = sh("sleep 30 & sleep 30; wait");
        assert_eq!(
            supervise(&mut child, Duration::from_millis(200), None).unwrap(),
            124
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        let group = Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
        let gone = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            rustix::process::test_kill_process_group(group).is_err()
        });
        assert!(gone, "the background sleep ended with the group");
    }

    #[test]
    fn a_command_that_ignores_term_is_killed_after_k() {
        let mut child = sh("trap '' TERM; sleep 30");
        assert_eq!(
            supervise(
                &mut child,
                Duration::from_millis(100),
                Some(Duration::from_millis(200))
            )
            .unwrap(),
            137
        );
    }
}
