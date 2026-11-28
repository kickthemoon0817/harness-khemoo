//! A multiplexed connection to a device of revision 2 or later: many requests in progress at
//! once, their frames told apart by id, so one connection carries a holder's wait, renewals
//! and release.

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::time::Duration;

use fleet_proto::{
    Connection, ErrorCode, LEASE_REVISION, ProtoError, Request, RequestBody, Response,
    ResponseBody, Role, WireError,
};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::client::{protocol, unexpected};
use crate::registry::{Device, Timeouts};
use crate::transport::{self, Stream};

type Frames = mpsc::Sender<Result<ResponseBody, WireError>>;

struct Call {
    body: RequestBody,
    frames: Frames,
    sent: oneshot::Sender<Result<(), WireError>>,
}

/// A connection whose driver task owns the stream; dropping it closes the connection, and
/// with it every request still in progress on the device.
pub struct Mux {
    calls: mpsc::Sender<Call>,
    driver: JoinHandle<()>,
    timeouts: Timeouts,
}

impl Drop for Mux {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

impl Mux {
    /// Connects asking for `role`. A device before revision 2 cannot decode the `lease`
    /// role nor answer its requests, so it is `not_supported` however its hello went.
    pub async fn connect(
        device: &Device,
        timeouts: Timeouts,
        role: Role,
    ) -> Result<Self, WireError> {
        let (conn, hello) = transport::connect(device, &timeouts, role).await?;
        if hello.revision < LEASE_REVISION {
            return Err(WireError::new(
                ErrorCode::NotSupported,
                format!(
                    "the device reads protocol revision {}; leases need {LEASE_REVISION}",
                    hello.revision
                ),
            ));
        }
        let (calls, rx) = mpsc::channel(16);
        let driver = tokio::spawn(drive(conn, rx, timeouts.request));
        Ok(Self {
            calls,
            driver,
            timeouts,
        })
    }

    pub fn timeouts(&self) -> Timeouts {
        self.timeouts
    }

    /// Sends `body` and returns its frames as they come: an `error` frame, or the connection
    /// failing, as `Err`. The channel closes after the request's last frame.
    pub async fn start(
        &self,
        body: RequestBody,
    ) -> Result<mpsc::Receiver<Result<ResponseBody, WireError>>, WireError> {
        let (frames, rx) = mpsc::channel(8);
        let (sent, ack) = oneshot::channel();
        self.calls
            .send(Call { body, frames, sent })
            .await
            .map_err(|_| gone())?;
        ack.await.map_err(|_| gone())??;
        Ok(rx)
    }

    /// One request with one answer frame, within `wait`.
    pub async fn call(&self, body: RequestBody, wait: Duration) -> Result<ResponseBody, WireError> {
        let mut rx = self.start(body).await?;
        match timeout(wait, rx.recv()).await {
            Err(_) => Err(transport::no_answer(wait)),
            Ok(None) => Err(gone()),
            Ok(Some(frame)) => frame,
        }
    }
}

fn gone() -> WireError {
    WireError::new(ErrorCode::Unreachable, "the device closed the connection")
}

/// Whether `body` is the last frame of its request.
fn last(body: &ResponseBody) -> bool {
    !matches!(
        body,
        ResponseBody::Event { .. } | ResponseBody::Waiting {} | ResponseBody::Artifact(_)
    )
}

/// Writes each call's request and routes each frame to its call by id, until the
/// connection fails, which fails every call still open.
async fn drive(
    mut conn: Connection<Stream>,
    mut calls: mpsc::Receiver<Call>,
    send_limit: Duration,
) {
    let mut open: HashMap<u64, Frames> = HashMap::new();
    let mut last_id = 0u64;
    let failure = loop {
        tokio::select! {
            call = calls.recv() => {
                let Some(Call { body, frames, sent }) = call else { return };
                last_id += 1;
                let Some(id) = NonZeroU64::new(last_id) else {
                    let _ = sent.send(Err(protocol("request ids exhausted")));
                    continue;
                };
                match timeout(send_limit, conn.send(&Request { id, body })).await {
                    Ok(Ok(())) => {
                        open.insert(last_id, frames);
                        let _ = sent.send(Ok(()));
                    }
                    Ok(Err(e)) => {
                        let e = WireError::new(ErrorCode::Unreachable, format!("connection lost: {e}"));
                        let _ = sent.send(Err(e.clone()));
                        break e;
                    }
                    Err(_) => {
                        let e = transport::no_answer(send_limit);
                        let _ = sent.send(Err(e.clone()));
                        break e;
                    }
                }
            }
            frame = conn.recv::<Response>() => {
                let Response { id, body } = match frame {
                    Ok(Some(r)) => r,
                    Ok(None) => break gone(),
                    Err(e @ (ProtoError::Decode(_) | ProtoError::TooLarge)) => break protocol(e.to_string()),
                    Err(e) => break WireError::new(ErrorCode::Unreachable, format!("connection lost: {e}")),
                };
                if id == 0 {
                    break match body {
                        ResponseBody::Error(e) => e,
                        other => unexpected(&other),
                    };
                }
                let Some(frames) = open.get(&id) else {
                    break protocol(format!("an answer to request {id}, which is not open"));
                };
                let done = last(&body);
                let item = match body {
                    ResponseBody::Error(e) => Err(e),
                    other => Ok(other),
                };
                // A caller that stopped listening has given its request up.
                let _ = frames.send(item).await;
                if done {
                    open.remove(&id);
                }
            }
        }
    };
    for (_, frames) in open.drain() {
        let _ = frames.send(Err(failure.clone())).await;
    }
    while let Ok(Call { sent, .. }) = calls.try_recv() {
        let _ = sent.send(Err(failure.clone()));
    }
}
