//! fleetd's local transport on Windows: a named pipe in place of the unix socket. Pipe names are
//! one namespace for every user of the machine, with no directory to keep others out, so both
//! ends check the other: the pipe's DACL lets only this user and SYSTEM open it, fleetd closes a
//! client whose process is not this user's before reading a frame, and a client closes a pipe
//! whose owner is not this user, one another user may have made first to catch fleet's clients,
//! and lets no server act as it.

use std::fs::OpenOptions;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::OwnedHandle;
use std::time::Duration;

use interprocess::os::windows::named_pipe::PipeListenerOptions;
use interprocess::os::windows::named_pipe::pipe_mode::Bytes;
use interprocess::os::windows::named_pipe::tokio::{PipeListener, PipeStream};
use interprocess::os::windows::security_descriptor::SecurityDescriptor;
use widestring::U16CString;

use crate::identity::{SYSTEM, me};

/// A connection over a pipe, either end.
pub type Stream = PipeStream<Bytes, Bytes>;

/// What every local pipe's name starts with.
pub const PREFIX: &str = r"\\.\pipe\";
/// How long a client waits for a free instance of a pipe that has one but is busy.
const BUSY_WAIT: Duration = Duration::from_secs(10);
/// `ERROR_PIPE_BUSY`: every instance has a client.
const ERROR_PIPE_BUSY: i32 = 231;
/// The client end is read through tokio, which needs overlapped I/O.
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
/// The server may learn who the client is, and never act as it: a server another user made, if
/// one holds the privilege to impersonate, gets nothing of the client's rights.
const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;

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
    /// The next client, and its process id as Windows recorded it when it connected. A client
    /// that connected and left before this waited on its instance does not stop the next: tokio
    /// takes the instance it left (`ERROR_NO_DATA`) as connected, so it is handed out, its id
    /// unreadable or its end closed, and dropped, and the next instance is already listening.
    pub async fn accept(&self) -> io::Result<(Stream, u32)> {
        loop {
            let stream = self.0.accept().await?;
            if let Ok(pid) = stream.client_process_id() {
                return Ok((stream, pid));
            }
        }
    }
}

/// Connects to pipe `name`, refusing it unless the pipe is owned by this user, or SYSTEM or the
/// Administrators, as one an elevated fleetd made is. The owner is read from the open handle,
/// not from a process the server's id may name by then. The server may identify the client but
/// never impersonate it.
pub async fn connect(name: &str) -> io::Result<Stream> {
    let deadline = tokio::time::Instant::now() + BUSY_WAIT;
    let file = loop {
        let opened = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(name);
        match opened {
            Err(e)
                if e.raw_os_error() == Some(ERROR_PIPE_BUSY)
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            other => break other?,
        }
    };
    if let Some(why) = crate::acl::owner_not_mine(&file)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{name}: the pipe {why}"),
        ));
    }
    Ok(Stream::try_from(OwnedHandle::from(file))?)
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::identity::same_user;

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
    async fn a_client_gone_before_accept_waits_does_not_wedge_the_pipe() {
        let name = name("wedge");
        let listener = listen(&name).unwrap();
        // It connects to the one instance, and leaves before any accept waits on it.
        drop(connect(&name).await.unwrap());
        // The server knows the next client by the byte it sends. The one that left may still
        // take a write: tokio closes its handle only once its cancelled read completes, later
        // in the runtime. Served in its place, it would end the loop and drop the listener,
        // and the next client would find no pipe at all.
        let accepting = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut byte = [0u8; 1];
                if stream.read_exact(&mut byte).await.is_ok() {
                    stream.write_all(&byte).await.unwrap();
                    stream.flush().await.unwrap();
                    return;
                }
            }
        });
        let next = async {
            let mut client = connect(&name).await.unwrap();
            client.write_all(b"x").await.unwrap();
            let mut byte = [0u8; 1];
            client.read_exact(&mut byte).await.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(20), next)
            .await
            .expect("the next client was served");
        accepting.await.unwrap();
    }

    #[tokio::test]
    async fn no_server_is_an_error_not_a_wait() {
        let started = std::time::Instant::now();
        assert!(connect(&name("nobody")).await.is_err());
        assert!(started.elapsed() < BUSY_WAIT);
    }
}
