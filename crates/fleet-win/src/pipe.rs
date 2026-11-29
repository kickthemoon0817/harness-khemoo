//! fleetd's local transport on Windows: a named pipe in place of the unix socket. Pipe names are
//! one namespace for every user of the machine, with no directory to keep others out, so both
//! ends check the other: the pipe's DACL lets only this user and SYSTEM open it, fleetd closes a
//! client whose process is not this user's before reading a frame, and a client closes a pipe
//! whose server is not this user's, one another user may have made first to catch fleet's
//! clients.

use std::io;
use std::time::Duration;

use interprocess::ConnectWaitMode;
use interprocess::os::windows::named_pipe::PipeListenerOptions;
use interprocess::os::windows::named_pipe::pipe_mode::Bytes;
use interprocess::os::windows::named_pipe::tokio::{PipeListener, PipeStream};
use interprocess::os::windows::security_descriptor::SecurityDescriptor;
use widestring::U16CString;

use crate::identity::{SYSTEM, me, same_user};

/// A connection over a pipe, either end.
pub type Stream = PipeStream<Bytes, Bytes>;

/// What every local pipe's name starts with.
pub const PREFIX: &str = r"\\.\pipe\";
/// How long a client waits for a free instance of a pipe that has one but is busy.
const BUSY_WAIT: Duration = Duration::from_secs(10);

/// Whether `name` names a pipe on this machine: [`PREFIX`], then a name without a backslash,
/// 256 characters in all at most, as Windows allows.
pub fn is_pipe_name(name: &str) -> bool {
    name.len() <= 256
        && name
            .strip_prefix(PREFIX)
            .is_some_and(|n| !n.is_empty() && !n.contains(['\\', '\0']))
}

/// This user's fleetd's pipe when the config names none: one per user, by SID.
pub fn default_name() -> io::Result<String> {
    Ok(format!("{PREFIX}fleetd-{}", me()?))
}

/// The server end of a pipe.
pub struct Listener(PipeListener<Bytes, Bytes>);

/// Creates pipe `name`. Creation fails when any instance of it exists, whoever made it, so a
/// pipe another user made first is never shared. Only this user and SYSTEM may open it, from
/// this machine only.
pub fn listen(name: &str) -> io::Result<Listener> {
    let sddl = format!("D:P(A;;GA;;;{SYSTEM})(A;;GA;;;{})", me()?);
    let sddl = U16CString::from_str(sddl).map_err(io::Error::other)?;
    let listener = PipeListenerOptions::new()
        .path(name)
        .security_descriptor(Some(SecurityDescriptor::deserialize(&sddl)?))
        .accept_remote(false)
        .create_tokio_duplex::<Bytes>()?;
    Ok(Listener(listener))
}

impl Listener {
    /// The next client, and its process id as Windows recorded it when it connected.
    pub async fn accept(&self) -> io::Result<(Stream, u32)> {
        let stream = self.0.accept().await?;
        let pid = stream.client_process_id()?;
        Ok((stream, pid))
    }
}

/// Connects to pipe `name`, refusing it unless its server runs as this user.
pub async fn connect(name: &str) -> io::Result<Stream> {
    let stream =
        Stream::connect_by_path_with_wait_mode(name, ConnectWaitMode::Timeout(BUSY_WAIT)).await?;
    let server = stream.server_process_id()?;
    if !same_user(server) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{name}: its server, process {server}, is not this user's"),
        ));
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    fn name(what: &str) -> String {
        format!("{PREFIX}fleet-win-test-{what}-{}", std::process::id())
    }

    #[test]
    fn pipe_names_are_local_and_flat() {
        assert!(is_pipe_name(r"\\.\pipe\fleetd-S-1-5-21-1"));
        assert!(!is_pipe_name(r"\\.\pipe\"));
        assert!(!is_pipe_name(r"\\.\pipe\a\b"));
        assert!(!is_pipe_name(r"\\server\pipe\fleetd"));
        assert!(!is_pipe_name(r"C:\fleetd.sock"));
        assert!(!is_pipe_name(&format!("{PREFIX}{}", "x".repeat(250))));
        assert!(is_pipe_name(&default_name().unwrap()));
    }

    #[tokio::test]
    async fn this_user_s_client_and_server_find_each_other() {
        let name = name("pair");
        let listener = listen(&name).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, pid) = listener.accept().await.unwrap();
            assert_eq!(pid, std::process::id());
            assert!(same_user(pid));
            let mut buf = [0u8; 5];
            stream.read_exact(&mut buf).await.unwrap();
            stream.write_all(&buf).await.unwrap();
            stream.flush().await.unwrap();
        });
        let mut client = connect(&name).await.unwrap();
        client.write_all(b"hello").await.unwrap();
        let mut back = [0u8; 5];
        client.read_exact(&mut back).await.unwrap();
        assert_eq!(&back, b"hello");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_second_server_of_the_same_name_is_refused() {
        let name = name("twice");
        let _first = listen(&name).unwrap();
        assert!(listen(&name).is_err());
    }

    #[tokio::test]
    async fn a_client_that_leaves_at_once_does_not_stop_the_next() {
        let name = name("leaver");
        let listener = listen(&name).unwrap();
        let accepting = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.write_all(b"x").await;
            }
        });
        drop(connect(&name).await.unwrap());
        let mut second = connect(&name).await.unwrap();
        let mut byte = [0u8; 1];
        second.read_exact(&mut byte).await.unwrap();
        accepting.await.unwrap();
    }

    #[tokio::test]
    async fn no_server_is_an_error_not_a_wait() {
        let started = std::time::Instant::now();
        assert!(connect(&name("nobody")).await.is_err());
        assert!(started.elapsed() < BUSY_WAIT);
    }
}
