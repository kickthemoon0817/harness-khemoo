//! `harness lock`: the launcher's slot and supervisor locks, which the shell holds on a descriptor
//! of its own, so the tick it starts inherits the descriptor and keeps the lock after its runner
//! ends.
//!
//! A lock is `File::lock`'s, `flock` on the open file: it belongs to the open file the descriptor
//! names, not to a process, so `take` locks the file the caller opened on its stdin, and the lock
//! outlives this command for as long as any process keeps a descriptor of that file open. It is the
//! lock util-linux's `flock` takes, so either sees the other's.

use std::fs::{File, OpenOptions, TryLockError};
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(clap::Args)]
#[command(after_help = "\
take locks the file open on stdin (`harness lock take <&\"$fd\"` after `exec {fd}>file`) and exits 0,
or exits 1 when another open file holds it; wait waits for that lock instead, as `flock FD` does.
test exits 0 when no one holds FILE's lock, creating the file, else 1. Each exits 2 when the lock
cannot be tried.")]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Take the lock of the file open on stdin, without waiting.
    Take,
    /// Take the lock of the file open on stdin, waiting for it.
    Wait,
    /// Whether FILE's lock is free.
    Test { file: PathBuf },
}

pub fn run(args: &Args) -> ExitCode {
    let file = match &args.command {
        Command::Take | Command::Wait => std::io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .map(File::from)
            .map_err(|error| format!("stdin: {error}")),
        Command::Test { file } => OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(file)
            .map_err(|error| format!("{}: {error}", file.display())),
    };
    let wait = matches!(args.command, Command::Wait);
    // A shell whose stdin was closed hands this /dev/null, whose lock would mean nothing.
    let file = file.and_then(|file| match file.metadata() {
        Ok(meta) if meta.is_file() => Ok(file),
        Ok(_) => Err("stdin is not a regular file: open the lock file on it".to_owned()),
        Err(error) => Err(format!("stdin: {error}")),
    });
    let result = file.and_then(|file| {
        let taken = if wait {
            file.lock().map_err(TryLockError::Error)
        } else {
            file.try_lock()
        };
        match taken {
            Ok(()) => Ok(true),
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(error)) => Err(error.to_string()),
        }
    });
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(message) => {
            eprintln!("harness lock: {message}");
            ExitCode::from(2)
        }
    }
}
