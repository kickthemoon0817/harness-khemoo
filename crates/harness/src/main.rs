use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "harness", version, about = "The harness's own tools")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Lint what a tick is about to post to GitHub against prompts/public-record.md.
    Lint(harness::lint::Args),
    /// Print how many queued issues a tick could claim now.
    Claimable(harness::claimable::Args),
    /// Serve the status dashboard on 127.0.0.1.
    Dashboard(harness::dashboard::Args),
    /// List the live ticks of this harness state directory.
    Ticks(harness::ticks::Args),
    /// Print the usage windows of each agent, and the ticks they allow.
    Usage(harness::usage::Args),
    /// Print each agent account's sign-in and usage, or the folder a tick on one runs with.
    Accounts(harness::accounts::Args),
    /// Print one bounded, redacted snapshot of the harness for the supervisor.
    Health(harness::health::Args),
    /// Apply, show or clear the supervisor's directive.
    Directive(harness::directive::Args),
    /// Decide when the supervisor runs, and record its runs.
    Supervisor(harness::supervisor::Args),
    /// Pick an operator's comments out of an issue's.
    Operator(harness::operator::Args),
    /// Run a command under a lease on a fleet resource, for the tick this runs under.
    #[cfg(unix)]
    Lease(harness::lease::Args),
    /// Queue fixed work on a fleet device's runner for the tick this runs under, and follow it.
    #[cfg(unix)]
    Job(harness::job::Args),
    /// Print this host's OS family, architecture and the capabilities the harness relies on.
    Platform(harness::platform::Args),
    /// Claim an issue for the caller's tick, give it up, or say who holds it.
    Claim(harness::claim::ClaimArgs),
    /// Take the merge slot for the caller's tick, give it up, or say who holds it.
    MergeLock(harness::claim::MergeLockArgs),
    /// Print the pid of the tick the caller runs under.
    TickPid(harness::ticks::TickPidArgs),
    /// Print each setting's effective value and where it came from.
    Config(harness::config::Args),
    /// Print a process's start time and boot, as a slot file records them (the runner's).
    Identity(harness::process::Args),
    /// Take or test a slot lock on behalf of the launcher's shell.
    #[cfg(unix)]
    Lock(harness::lock::Args),
    /// Run a command in a session and process group of its own (the runner's).
    #[cfg(unix)]
    Session(harness::session::Args),
    /// Run a command under a time limit, as GNU timeout does.
    #[cfg(unix)]
    Timeout(harness::timeout::Args),
    /// Check this host's default route and DNS: is the local network up?
    Net(harness::net::Args),
    /// Commit a paused issue's edits as a WIP commit on its own branch, never to the stash.
    PauseEdits(harness::pause::Args),
    /// Release queued issues whose dependencies closed, under the cap, that overlap no work.
    Release(harness::release::Args),
    /// File the model defects the harness detects as AI defect issues on `DEFECT_REPO`.
    Defects(harness::defects::Args),
    /// Show the projects this host serves, its pause, and split the next ticks among them.
    Host(harness::host::Args),
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        // GNU timeout's own failures exit 125, which no command's status is mistaken for.
        Err(error)
            if error.use_stderr() && std::env::args().nth(1).as_deref() == Some("timeout") =>
        {
            let _ = error.print();
            return ExitCode::from(125);
        }
        Err(error) => error.exit(),
    };
    match cli.command {
        Command::Lint(args) => harness::lint::run(&args),
        Command::Claimable(args) => harness::claimable::run(&args),
        Command::Dashboard(args) => harness::dashboard::run(&args),
        Command::Ticks(args) => harness::ticks::run(&args),
        Command::Usage(args) => harness::usage::run(&args),
        Command::Accounts(args) => harness::accounts::run(&args),
        Command::Health(args) => harness::health::run(&args),
        Command::Directive(args) => harness::directive::run(&args),
        Command::Supervisor(args) => harness::supervisor::run(&args),
        Command::Operator(args) => harness::operator::run(&args),
        #[cfg(unix)]
        Command::Lease(args) => harness::lease::run(&args),
        #[cfg(unix)]
        Command::Job(args) => harness::job::run(&args),
        Command::Platform(args) => harness::platform::run(&args),
        Command::Claim(args) => harness::claim::claim(&args),
        Command::MergeLock(args) => harness::claim::merge_lock(&args),
        Command::TickPid(args) => harness::ticks::tick_pid(&args),
        Command::Config(args) => harness::config::run(&args),
        Command::Identity(args) => harness::process::run(&args),
        #[cfg(unix)]
        Command::Lock(args) => harness::lock::run(&args),
        #[cfg(unix)]
        Command::Session(args) => harness::session::run(&args),
        #[cfg(unix)]
        Command::Timeout(args) => harness::timeout::run(&args),
        Command::Net(args) => harness::net::run(&args),
        Command::PauseEdits(args) => harness::pause::run(&args),
        Command::Host(args) => harness::host::run(&args),
        Command::Release(args) => harness::release::run(&args),
        Command::Defects(args) => harness::defects::run(&args),
    }
}
