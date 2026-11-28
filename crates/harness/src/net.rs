//! `harness net`: whether this host's own network is up, so an outage here is told apart from a
//! remote host that is down. Two checks, neither of which sends data to anyone: a default route
//! (the kernel's route lookup for a UDP socket's connect, which sends no packet) and DNS (GitHub's
//! API host resolves).

use std::net::{ToSocketAddrs, UdpSocket};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

use serde::Serialize;

/// The host the API calls of every tick go to; resolving it is the DNS check.
const DNS_HOST: &str = "api.github.com";
const DNS_TIMEOUT: Duration = Duration::from_secs(3);
/// Documentation addresses (RFC 5737, RFC 3849): only the route to them is looked up, and
/// nothing is ever sent there.
const ROUTE_PROBES: [&str; 2] = ["192.0.2.1:53", "[2001:db8::1]:53"];

#[derive(clap::Args)]
#[command(after_help = "\
Prints `up` or `down: <why>` and exits 0 when this host has a default route and api.github.com
resolves within 3 s, 1 when either fails. Nothing is sent but the DNS query.")]
pub struct Args {
    /// Print the reading as one JSON document.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Serialize)]
pub struct Reading {
    pub up: bool,
    pub route: bool,
    pub dns: bool,
    pub host: &'static str,
    /// Why it is down, for the log; none when it is up.
    pub error: Option<String>,
}

pub fn run(args: &Args) -> ExitCode {
    let reading = check();
    if args.json {
        match serde_json::to_string(&reading) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("harness net: {error}");
                return ExitCode::from(2);
            }
        }
    } else {
        println!("{}", line(&reading));
    }
    if reading.up {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

pub fn check() -> Reading {
    let route = route();
    let dns = resolve(DNS_HOST, DNS_TIMEOUT);
    reading(route, dns)
}

fn reading(route: Result<(), String>, dns: Result<(), String>) -> Reading {
    let (route, dns, error) = match (route, dns) {
        (Err(why), dns) => (
            false,
            dns.is_ok(),
            Some(format!("no default route ({why})")),
        ),
        (Ok(()), Err(why)) => (
            true,
            false,
            Some(format!("{DNS_HOST} does not resolve ({why})")),
        ),
        (Ok(()), Ok(())) => (true, true, None),
    };
    Reading {
        up: error.is_none(),
        route,
        dns,
        host: DNS_HOST,
        error,
    }
}

fn line(reading: &Reading) -> String {
    match &reading.error {
        None => "up".to_owned(),
        Some(why) => format!("down: {why}"),
    }
}

/// A route over IPv4 or IPv6 is enough.
fn route() -> Result<(), String> {
    let mut last = String::new();
    for probe in ROUTE_PROBES {
        let bind = if probe.starts_with('[') {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        match UdpSocket::bind(bind).and_then(|socket| socket.connect(probe)) {
            Ok(()) => return Ok(()),
            Err(error) => last = error.to_string(),
        }
    }
    Err(last)
}

/// getaddrinfo cannot be given a deadline, so it runs on a thread that is left behind when it
/// outlasts `timeout`.
fn resolve(host: &'static str, timeout: Duration) -> Result<(), String> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let outcome = (host, 443)
            .to_socket_addrs()
            .map_err(|error| error.to_string())
            .and_then(|mut addresses| {
                addresses
                    .next()
                    .map(|_| ())
                    .ok_or_else(|| "no address".to_owned())
            });
        let _ = sender.send(outcome);
    });
    receiver
        .recv_timeout(timeout)
        .unwrap_or_else(|_| Err(format!("no answer in {} s", timeout.as_secs())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn up_only_with_a_route_and_an_answer() {
        let up = reading(Ok(()), Ok(()));
        assert!(up.up && up.error.is_none());
        assert_eq!(line(&up), "up");

        let no_route = reading(Err("Network is unreachable".into()), Err("x".into()));
        assert!(!no_route.up && !no_route.route && !no_route.dns);
        assert_eq!(
            line(&no_route),
            "down: no default route (Network is unreachable)"
        );

        let no_dns = reading(Ok(()), Err("Temporary failure in name resolution".into()));
        assert!(!no_dns.up && no_dns.route);
        assert_eq!(
            line(&no_dns),
            "down: api.github.com does not resolve (Temporary failure in name resolution)"
        );
    }

    #[test]
    fn a_name_that_cannot_resolve_fails() {
        // `.invalid` never resolves (RFC 2606), whether or not this host has a network.
        assert!(resolve("no-such-host.invalid", DNS_TIMEOUT).is_err());
    }
}
