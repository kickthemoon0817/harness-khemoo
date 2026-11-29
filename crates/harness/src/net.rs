//! `harness net`: whether this host's own network is up, so an outage here is told apart from a
//! remote host that is down. No check sends data to anyone: the route check is the kernel's route
//! lookup for a UDP socket's connect, which sends no packet; the DNS check resolves GitHub's API
//! host; the proxy check resolves the proxy and opens a TCP connection to it, then closes it.

use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

use serde::Serialize;

use crate::home::env_nonempty;

/// The host the API calls of every tick go to; resolving it is the DNS check.
const DNS_HOST: &str = "api.github.com";
const TIMEOUT: Duration = Duration::from_secs(3);
/// Documentation addresses (RFC 5737, RFC 3849): only the route to them is looked up, and
/// nothing is ever sent there.
const ROUTE_PROBES: [&str; 2] = ["192.0.2.1:53", "[2001:db8::1]:53"];
const PROXY_VARIABLES: [&str; 4] = ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"];
const NO_PROXY_VARIABLES: [&str; 2] = ["NO_PROXY", "no_proxy"];

#[derive(clap::Args)]
#[command(after_help = "\
Prints `up` or `down: <why>`, and exits 0 when up, 1 when down and 2 on a NET_CHECK it does not
know. NET_CHECK picks the check: `dns`, a default route and api.github.com resolving within 3 s;
`route`, the default route alone; `off`, always up; `auto` or unset, the proxy that HTTPS_PROXY or
HTTP_PROXY names when one is set and NO_PROXY does not exempt api.github.com (it resolves and takes
a TCP connection within 3 s), else `dns`.
A host that reaches GitHub only through a proxy has neither a default route nor DNS for it.")]
pub struct Args {
    /// Print the reading as one JSON document.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Check {
    Off,
    Route,
    Dns,
    Proxy { host: String, port: u16 },
}

#[derive(Debug, Serialize)]
pub struct Reading {
    pub up: bool,
    /// off, route, dns or proxy.
    pub check: &'static str,
    /// What was checked: the DNS host, or the proxy's `host:port`, never its credentials.
    pub target: String,
    /// Why it is down, for the log; none when it is up.
    pub error: Option<String>,
}

pub fn run(args: &Args) -> ExitCode {
    let setting = env_nonempty("NET_CHECK").map(|value| value.to_string_lossy().into_owned());
    let exempt = NO_PROXY_VARIABLES
        .iter()
        .find_map(|name| env_nonempty(name))
        .is_some_and(|list| exempts(&list.to_string_lossy(), DNS_HOST));
    let proxy = PROXY_VARIABLES
        .iter()
        .find_map(|name| env_nonempty(name))
        .map(|value| value.to_string_lossy().into_owned())
        .filter(|_| !exempt);
    let check = match choose(setting.as_deref(), proxy.as_deref()) {
        Ok(check) => check,
        Err(message) => {
            eprintln!("harness net: {message}");
            return ExitCode::from(2);
        }
    };
    let reading = measure(&check);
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

fn choose(setting: Option<&str>, proxy: Option<&str>) -> Result<Check, String> {
    match setting.unwrap_or("auto") {
        "off" => Ok(Check::Off),
        "route" => Ok(Check::Route),
        "dns" => Ok(Check::Dns),
        "auto" => match proxy {
            Some(url) => proxy_of(url).map(|(host, port)| Check::Proxy { host, port }),
            None => Ok(Check::Dns),
        },
        other => Err(format!(
            "NET_CHECK is '{other}': it must be off, route, dns or auto"
        )),
    }
}

/// Whether a `NO_PROXY` list, `*` or comma-separated hosts and domains (`github.com`,
/// `.github.com`), sends `host` around the proxy.
fn exempts(list: &str, host: &str) -> bool {
    list.split(',').map(str::trim).any(|entry| {
        let domain = entry.trim_start_matches('.');
        entry == "*"
            || (!domain.is_empty()
                && (host.eq_ignore_ascii_case(domain)
                    || host
                        .to_ascii_lowercase()
                        .ends_with(&format!(".{}", domain.to_ascii_lowercase()))))
    })
}

/// The host and port of a proxy URL, `[scheme://][user[:password]@]host[:port][/...]`; the port
/// defaults to the scheme's.
fn proxy_of(url: &str) -> Result<(String, u16), String> {
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    let scheme = scheme.to_ascii_lowercase();
    let rest = rest.split('/').next().unwrap_or_default();
    let authority = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
    let default_port = match scheme.as_str() {
        "https" => 443,
        s if s.starts_with("socks") => 1080,
        _ => 80,
    };
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, after) = bracketed
            .split_once(']')
            .ok_or("the proxy's IPv6 address has no closing ]")?;
        (host, after.strip_prefix(':'))
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let port = match port {
        Some(port) => port
            .parse()
            .map_err(|_| "the proxy's port is not a number".to_owned())?,
        None => default_port,
    };
    if host.is_empty() {
        return Err("the proxy names no host".to_owned());
    }
    Ok((host.to_owned(), port))
}

fn measure(check: &Check) -> Reading {
    let (name, target, outcome) = match check {
        Check::Off => ("off", String::new(), Ok(())),
        Check::Route => (
            "route",
            "default route".to_owned(),
            route().map_err(|why| format!("no default route ({why})")),
        ),
        Check::Dns => (
            "dns",
            DNS_HOST.to_owned(),
            route()
                .map_err(|why| format!("no default route ({why})"))
                .and_then(|()| {
                    resolve(DNS_HOST.to_owned(), 443, TIMEOUT)
                        .map(|_| ())
                        .map_err(|why| format!("{DNS_HOST} does not resolve ({why})"))
                }),
        ),
        Check::Proxy { host, port } => {
            let target = format!("{host}:{port}");
            let outcome = resolve(host.clone(), *port, TIMEOUT)
                .map_err(|why| format!("the proxy {target} does not resolve ({why})"))
                .and_then(|address| {
                    TcpStream::connect_timeout(&address, TIMEOUT)
                        .map(drop)
                        .map_err(|why| format!("the proxy {target} takes no connection ({why})"))
                });
            ("proxy", target, outcome)
        }
    };
    Reading {
        up: outcome.is_ok(),
        check: name,
        target,
        error: outcome.err(),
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

/// The first address of `host`. getaddrinfo cannot be given a deadline, so it runs on a thread
/// that is left behind when it outlasts `timeout`.
fn resolve(host: String, port: u16, timeout: Duration) -> Result<SocketAddr, String> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let outcome = (host.as_str(), port)
            .to_socket_addrs()
            .map_err(|error| error.to_string())
            .and_then(|mut addresses| addresses.next().ok_or_else(|| "no address".to_owned()));
        let _ = sender.send(outcome);
    });
    receiver
        .recv_timeout(timeout)
        .unwrap_or_else(|_| Err(format!("no answer in {} s", timeout.as_secs())))
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn the_setting_and_a_proxy_pick_the_check() {
        assert_eq!(choose(None, None), Ok(Check::Dns));
        assert_eq!(choose(Some("auto"), None), Ok(Check::Dns));
        assert_eq!(choose(Some("dns"), Some("http://p:3128")), Ok(Check::Dns));
        assert_eq!(choose(Some("route"), None), Ok(Check::Route));
        assert_eq!(choose(Some("off"), Some("http://p:3128")), Ok(Check::Off));
        assert_eq!(
            choose(None, Some("http://user:secret@proxy.example:3128/")),
            Ok(Check::Proxy {
                host: "proxy.example".into(),
                port: 3128
            })
        );
        assert!(
            choose(Some("on"), None)
                .unwrap_err()
                .contains("NET_CHECK is 'on'")
        );
    }

    #[test]
    fn no_proxy_exempts_the_api_host() {
        for list in [
            "*",
            "api.github.com",
            "localhost, .github.com",
            "GitHub.com",
        ] {
            assert!(exempts(list, DNS_HOST), "{list}");
        }
        for list in ["", "example.com", "hub.com", ".", "github.com.example"] {
            assert!(!exempts(list, DNS_HOST), "{list}");
        }
    }

    #[test]
    fn reads_a_proxy_url() {
        for (url, host, port) in [
            ("proxy.example:8080", "proxy.example", 8080),
            ("https://proxy.example", "proxy.example", 443),
            ("HTTPS://proxy.example", "proxy.example", 443),
            ("http://proxy.example", "proxy.example", 80),
            ("socks5://u:p@10.0.0.1", "10.0.0.1", 1080),
            ("http://[2001:db8::2]:3128/", "2001:db8::2", 3128),
        ] {
            assert_eq!(proxy_of(url), Ok((host.to_owned(), port)), "{url}");
        }
        assert!(proxy_of("http://:3128").is_err());
        assert!(proxy_of("http://p:port").is_err());
    }

    #[test]
    fn off_is_up_and_a_proxy_is_checked_by_connecting() {
        let off = measure(&Check::Off);
        assert!(off.up);
        assert_eq!(line(&off), "up");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let up = measure(&Check::Proxy {
            host: "127.0.0.1".into(),
            port,
        });
        assert!(up.up, "{up:?}");
        assert_eq!(up.target, format!("127.0.0.1:{port}"));
        drop(listener);
        let down = measure(&Check::Proxy {
            host: "127.0.0.1".into(),
            port,
        });
        assert!(!down.up);
        assert!(
            line(&down).starts_with(&format!(
                "down: the proxy 127.0.0.1:{port} takes no connection"
            )),
            "{}",
            line(&down)
        );
    }

    #[test]
    fn a_name_that_cannot_resolve_fails() {
        // `.invalid` never resolves (RFC 2606), whether or not this host has a network.
        assert!(resolve("no-such-host.invalid".into(), 443, TIMEOUT).is_err());
    }
}
