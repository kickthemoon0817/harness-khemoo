//! `harness platform`: this host's platform record (fleet-proto's [`Platform`]), which
//! `platform_load` in lib/instance.sh reads once per script and fleetd reports for its device.

use std::fmt::Write as _;
use std::process::ExitCode;

use fleet_proto::{Capability, Platform};

#[derive(clap::Args)]
#[command(after_help = "\
Prints one `name value` line each: family (linux, macos, freebsd, windows or other), arch, then
each capability, `yes` or `no`, except timeout, which is the command (timeout or gtimeout) or
`no`. Tools are looked for on the PATH this runs with.")]
pub struct Args {
    /// Print the record as one JSON document, as fleetd reports it.
    #[arg(long)]
    json: bool,
}

pub fn run(args: &Args) -> ExitCode {
    let platform = Platform::detect();
    if args.json {
        match serde_json::to_string(&platform) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("harness platform: {error}");
                return ExitCode::from(1);
            }
        }
    } else {
        print!("{}", lines(&platform));
    }
    ExitCode::SUCCESS
}

fn lines(platform: &Platform) -> String {
    let caps = &platform.capabilities;
    let mut out = format!("family {}\narch {}\n", platform.family, platform.arch);
    for capability in Capability::ALL {
        let value = match capability {
            Capability::Timeout => caps.timeout.map_or("no", |t| t.as_str()),
            other if caps.has(other) => "yes",
            _ => "no",
        };
        let _ = writeln!(out, "{capability} {value}");
    }
    out
}

#[cfg(test)]
mod tests {
    use fleet_proto::{Capabilities, Family, TimeoutCommand};

    use super::*;

    #[test]
    fn prints_one_line_a_field() {
        let mac = Platform {
            family: Family::Macos,
            arch: "aarch64".parse().unwrap(),
            capabilities: Capabilities {
                timeout: Some(TimeoutCommand::Gtimeout),
                pgrep: true,
                ..Capabilities::default()
            },
        };
        assert_eq!(
            lines(&mac),
            "family macos\narch aarch64\nprocfs no\nflock no\nlslocks no\nsetsid no\n\
             gnu_stat no\ngnu_date no\ntimeout gtimeout\npgrep yes\n"
        );
    }
}
