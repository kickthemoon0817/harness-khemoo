//! fleetd's integration tests: config validation, the dispatch sandbox, the servers and
//! their auth, against a daemon run in-process or as the built binary. The Unix ones fake their
//! agents with /bin/sh and talk over the unix socket; `windows` runs Windows' own programs over
//! the named pipe.

#[cfg(unix)]
mod config;
#[cfg(unix)]
mod dispatch;
#[cfg(unix)]
mod jobs;
#[cfg(unix)]
mod leases;
#[cfg(unix)]
mod relay;
#[cfg(unix)]
mod server;
#[cfg(unix)]
mod support;
#[cfg(unix)]
mod tls;
#[cfg(windows)]
mod windows;
