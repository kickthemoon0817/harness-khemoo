//! `fleetd --stdio`: the ssh transport's relay from stdin and stdout to the daemon's socket, or
//! on Windows its named pipe.

use std::path::Path;

use fleet_proto::{
    ClientName, Connection, ErrorCode, Hello, PROTOCOL_VERSION, ProtoError, Response, Role,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use crate::server::send_hello;

/// Relays one connection from `client` (stdin and stdout, under ssh) to the daemon at
/// `socket`, asking for at most `cap`, and naming the key `name` when its pinned command gives
/// one. Returns the process exit code: 0 once either side has closed, 1 if the relay could not
/// be set up.
pub async fn run<T: AsyncRead + AsyncWrite + Unpin>(
    client: T,
    socket: &Path,
    cap: Role,
    name: Option<ClientName>,
) -> i32 {
    let mut client = Connection::new(client);
    let (asked, revision) = match client.recv_hello().await {
        Ok(hello) => (hello.role, hello.revision),
        Err(ProtoError::VersionMismatch { theirs, .. }) => {
            let msg = format!("fleetd speaks protocol {PROTOCOL_VERSION}, the client {theirs}");
            refuse(&mut client, ErrorCode::VersionMismatch, &msg).await;
            return 1;
        }
        Err(ProtoError::Decode(_)) => {
            refuse(
                &mut client,
                ErrorCode::BadRequest,
                "the hello did not decode",
            )
            .await;
            return 1;
        }
        Err(ProtoError::TooLarge) => {
            refuse(&mut client, ErrorCode::TooLarge, "the frame exceeds 1 MiB").await;
            return 1;
        }
        Err(_) => return 1,
    };
    #[cfg(unix)]
    let stream = tokio::net::UnixStream::connect(socket).await;
    // A pipe whose server is another user's is no fleetd of this user's.
    #[cfg(windows)]
    let stream = match socket.to_str() {
        Some(name) => fleet_win::pipe::connect(name).await,
        None => Err(std::io::Error::other("the pipe's name is not text")),
    };
    let Ok(stream) = stream else {
        refuse(&mut client, ErrorCode::Unavailable, "no fleetd is running").await;
        return 1;
    };
    let mut daemon = Connection::new(stream);
    let ours = Hello {
        protocol_version: PROTOCOL_VERSION,
        role: asked.min(cap),
        revision,
        client: name,
    };
    let granted = match daemon.client_hello_as(ours).await {
        Ok(hello) => hello,
        Err(ProtoError::VersionMismatch { theirs, .. }) => {
            let msg = format!("the relay speaks protocol {PROTOCOL_VERSION}, the daemon {theirs}");
            refuse(&mut client, ErrorCode::VersionMismatch, &msg).await;
            return 1;
        }
        Err(_) => {
            refuse(
                &mut client,
                ErrorCode::Unavailable,
                "the daemon closed the handshake",
            )
            .await;
            return 1;
        }
    };
    // The daemon's own hello, so the client learns the revision it is served at.
    if client.send(&granted).await.is_err() {
        return 1;
    }
    tracing::info!(role = %granted.role, "stdio relay connected");

    let (client, client_early) = client.into_parts();
    let (daemon, daemon_early) = daemon.into_parts();
    let (mut client_rx, mut client_tx) = tokio::io::split(client);
    let (mut daemon_rx, mut daemon_tx) = tokio::io::split(daemon);
    let forward = async {
        daemon_tx.write_all(&client_early).await?;
        tokio::io::copy(&mut client_rx, &mut daemon_tx).await
    };
    let back = async {
        client_tx.write_all(&daemon_early).await?;
        let n = tokio::io::copy(&mut daemon_rx, &mut client_tx).await?;
        client_tx.flush().await?;
        Ok::<_, std::io::Error>(n)
    };
    tokio::select! {
        _ = forward => {}
        _ = back => {}
    }
    0
}

/// Answers a client the relay cannot serve at all (its config does not load), so the hub
/// reports why instead of a broken handshake.
pub async fn refuse_client<T: AsyncRead + AsyncWrite + Unpin>(
    client: T,
    code: ErrorCode,
    message: &str,
) {
    let mut client = Connection::new(client);
    if !matches!(
        client.recv_hello().await,
        Err(ProtoError::Io(_) | ProtoError::Closed)
    ) {
        refuse(&mut client, code, message).await;
    }
}

async fn refuse<T: AsyncRead + AsyncWrite + Unpin>(
    client: &mut Connection<T>,
    code: ErrorCode,
    message: &str,
) {
    if send_hello(client, Role::Monitor).await {
        let _ = client.send(&Response::error(0, code, message)).await;
    }
}
