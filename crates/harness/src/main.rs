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
    Lease(harness::lease::Args),
    /// Queue fixed work on a fleet device's runner for the tick this runs under, and follow it.
    Job(harness::job::Args),
    /// Print this host's OS family, architecture and the capabilities the harness relies on.
    Platform(harness::platform::Args),
    /// Check this host's default route and DNS: is the local network up?
    Net(harness::net::Args),
    /// Commit a paused issue's edits as a WIP commit on its own branch, never to the stash.
    PauseEdits(harness::pause::Args),
}

fn main() -> ExitCode {
    match Cli::parse().command {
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
        Command::Lease(args) => harness::lease::run(&args),
        Command::Job(args) => harness::job::run(&args),
        Command::Platform(args) => harness::platform::run(&args),
        Command::Net(args) => harness::net::run(&args),
        Command::PauseEdits(args) => harness::pause::run(&args),
    }
}
