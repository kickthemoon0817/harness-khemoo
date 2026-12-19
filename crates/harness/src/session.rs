//! `harness session`: runs a command in a session and process group of its own, as util-linux's
//! `setsid` does, so a TERM to the tick's group reaches the agent and its tools but never the runner.
//!
//! It execs the command in its own place, so a shell's `$!` for `harness session … &` stays the
//! command's pid. A background job of a shell without job control is no group leader and can start
//! a session; a group leader cannot, so then the session starts in a child, as `setsid` forks.
//!
//! `--default-signals` also sets SIGINT and SIGQUIT back to their defaults for the command, as
//! `env --default-signal=INT,QUIT` does: a background job starts with both ignored, which every
//! tool would inherit, and bash keeps a signal ignored on entry ignored. A handler is installed for
//! each, and exec resets a handled signal to its default.

use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode};

#[derive(clap::Args)]
pub struct Args {
    /// Set SIGINT and SIGQUIT to their defaults for the command.
    #[arg(long)]
    default_signals: bool,
    /// The command and its arguments.
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

pub fn run(args: &Args) -> ExitCode {
    if args.default_signals
        && let Err(error) = handle_int_and_quit()
    {
        eprintln!("harness session: cannot reset SIGINT and SIGQUIT: {error}");
        return ExitCode::from(125);
    }
    if let Err(error) = rustix::process::setsid() {
        if error != rustix::io::Errno::PERM {
            eprintln!("harness session: setsid: {error}");
            return ExitCode::from(125);
        }
        // A child stays in this group, whose leader it is not.
        let respawned = std::env::current_exe()
            .and_then(|exe| Command::new(exe).args(std::env::args_os().skip(1)).spawn());
        return match respawned {
            Ok(_) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("harness session: {error}");
                ExitCode::from(125)
            }
        };
    }
    let error = Command::new(&args.command[0])
        .args(&args.command[1..])
        .exec();
    eprintln!("harness session: {}: {error}", args.command[0]);
    ExitCode::from(if error.kind() == std::io::ErrorKind::NotFound {
        127
    } else {
        126
    })
}

/// Installs a handler for SIGINT and SIGQUIT, which an exec, this process's or a child's, resets to
/// the default.
pub(crate) fn handle_int_and_quit() -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    let _entered = runtime.enter();
    // The streams may drop: the handlers stay installed for the life of the process.
    let _interrupt = signal(SignalKind::interrupt())?;
    let _quit = signal(SignalKind::quit())?;
    Ok(())
}
