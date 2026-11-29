//! The local and TLS listeners, with their network policy and auth, and the request loop
//! every transport shares. The local listener is the unix socket, and on Windows a named pipe.

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
#[cfg(unix)]
use anyhow::bail;
use fleet_proto::{
    ClientName, Connection, DispatchSpec, ErrorCode, Hello, LEASE_REVISION, ModelName,
    PROTOCOL_REVISION, PROTOCOL_VERSION, ProtoError, Request, RequestBody, Response, ResponseBody,
    Role, Session, SessionId, StatusReport, WireError,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::TlsAcceptor;

use crate::config::Config;
use crate::discovery::Discovery;
use crate::dispatch::Sessions;
use crate::inventory::Inventory;
use crate::jobs::Jobs;
use crate::leases::{Acquired, Leases};
use crate::logs::{self, Start};
use crate::records::Records;
use crate::tls::{self, PerIp};
use crate::{stopped, unix_now};

const PRUNE_EVERY: Duration = Duration::from_secs(60);
/// How long a discovery scan answers for, so a stream of `sessions` requests or lookups of
/// made-up `p-` ids costs at most one process-table scan per interval.
const DISCOVERY_FRESH: Duration = Duration::from_secs(2);
/// A pause after a failed `accept` (such as running out of descriptors), so the loop does
/// not spin while the cause persists.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
/// How often leases are checked for running out and for holders gone.
const SWEEP_EVERY: Duration = Duration::from_secs(1);
/// The most requests one multiplexed connection has in progress at once.
const MAX_IN_FLIGHT: usize = 64;
/// The most `logs` and `wait` streams one multiplexed connection has open at once. Each holds a
/// file open for as long as it runs, so they get a small share of their own, apart from the
/// short requests (renewals among them) that must always find room.
const MAX_STREAMS_PER_CONN: usize = 4;

/// The running daemon: its listeners and background tasks.
pub struct Running {
    socket: PathBuf,
    tls_addr: Option<SocketAddr>,
    shutdown: watch::Sender<bool>,
    tasks: JoinSet<()>,
}

impl Running {
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn tls_addr(&self) -> Option<SocketAddr> {
        self.tls_addr
    }

    /// Stops accepting and closes every connection. Dispatched sessions keep running on Unix;
    /// on Windows their Job Objects end them as fleetd exits.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown.send(true);
        while self.tasks.join_next().await.is_some() {}
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// Starts the daemon: loads the sessions, takes a first metrics sample, and binds the unix
/// socket and, with `[tls]`, the TCP listener. `tls` is [`tls::load`]'s result.
pub async fn start(cfg: Config, tls: Option<Arc<rustls::ServerConfig>>) -> anyhow::Result<Running> {
    let cfg = Arc::new(cfg);
    let sessions = Sessions::open(Arc::clone(&cfg)).context("state_dir")?;
    let inventory = Arc::new(Inventory::new(cfg.device.clone(), cfg.metrics.clone()));
    let leases =
        Leases::open(Arc::clone(&cfg), inventory.device().platform.as_ref()).context("leases")?;
    let jobs = Jobs::open(Arc::clone(&cfg), Arc::clone(&leases)).context("jobs")?;
    let nofile = raise_nofile();
    // At most a quarter of the open-file limit, so streams can never take the descriptors a
    // lease write or a renewal's connection needs.
    let streams = cfg
        .max_streams
        .min(usize::try_from(nofile / 4).unwrap_or(usize::MAX))
        .max(1);
    let daemon = Arc::new(Daemon {
        streams: Arc::new(Semaphore::new(streams)),
        tls_streams: Arc::new(Semaphore::new((streams / 2).max(1))),
        leases: Arc::clone(&leases),
        jobs: Arc::clone(&jobs),
        records: Records::new(Arc::clone(&cfg)),
        discovery: Arc::new(Discovery::new(&cfg)),
        discovered: tokio::sync::Mutex::new(None),
        conns: Arc::new(Semaphore::new(cfg.max_connections)),
        cfg: Arc::clone(&cfg),
        sessions,
        inventory: Arc::clone(&inventory),
    });

    let unix = bind_local(&cfg.unix.socket).await?;
    let tcp = match &cfg.tls {
        Some(t) => Some(
            TcpListener::bind(t.listen)
                .await
                .with_context(|| format!("binding {}", t.listen))?,
        ),
        None => None,
    };
    let tls_addr = tcp.as_ref().map(TcpListener::local_addr).transpose()?;

    let (shutdown, rx) = watch::channel(false);
    let mut tasks = JoinSet::new();
    tasks.spawn(Arc::clone(&daemon).unix_loop(unix, rx.clone()));
    // Once fleetd serves: stopping what an earlier run left can take each runner's kill grace.
    drop(tokio::task::spawn_blocking({
        let jobs = Arc::clone(&jobs);
        move || jobs.recover()
    }));
    if let (Some(tcp), Some(server_config), Some(t)) = (tcp, tls, &cfg.tls) {
        let policy = TlsPolicy {
            acceptor: TlsAcceptor::from(server_config),
            per_ip: PerIp::new(t.max_connections_per_ip),
            conns: Arc::new(Semaphore::new(t.max_connections)),
            handshakes: Arc::new(Semaphore::new(t.max_handshakes)),
        };
        tasks.spawn(Arc::clone(&daemon).tls_loop(tcp, policy, rx.clone()));
    }
    tasks.spawn(Arc::clone(&inventory).run(rx.clone()));
    tasks.spawn(prune_loop(Arc::clone(&daemon.sessions), rx.clone()));
    tasks.spawn(Arc::clone(&daemon.records).run(
        Arc::clone(&inventory),
        Arc::clone(&leases),
        Arc::clone(&jobs),
        rx.clone(),
    ));
    tasks.spawn(sweep_loop(leases, rx));
    tracing::info!(
        device = %cfg.device,
        socket = %cfg.unix.socket.display(),
        tls = ?tls_addr,
        "fleetd started"
    );
    Ok(Running {
        socket: cfg.unix.socket.clone(),
        tls_addr,
        shutdown,
        tasks,
    })
}

/// The local listener: the unix socket, or on Windows the named pipe.
#[cfg(unix)]
type LocalListener = UnixListener;
#[cfg(unix)]
type LocalStream = UnixStream;
#[cfg(windows)]
type LocalListener = fleet_win::pipe::Listener;
#[cfg(windows)]
type LocalStream = fleet_win::pipe::Stream;

/// Binds the socket 0600 in a private directory. A socket file nothing answers on is a
/// leftover and is replaced; one something answers on means another fleetd is running.
#[cfg(unix)]
async fn bind_local(path: &Path) -> anyhow::Result<UnixListener> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    let dir = path
        .parent()
        .context("unix.socket has no parent directory")?;
    crate::ensure_private_dir(dir).context("unix.socket")?;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            if UnixStream::connect(path).await.is_ok() {
                bail!("{}: another fleetd is running", path.display());
            }
            std::fs::remove_file(path)?;
        }
        Ok(_) => bail!("{}: exists and is not a socket", path.display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let listener =
        UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Creates the pipe, which only fleetd's user and SYSTEM may open. A pipe of that name that
/// exists already is never shared: it is another fleetd's, or one another user made first.
#[cfg(windows)]
#[allow(clippy::unused_async)]
async fn bind_local(path: &Path) -> anyhow::Result<fleet_win::pipe::Listener> {
    let name = path.to_str().context("unix.socket is not text")?;
    fleet_win::pipe::listen(name).map_err(|e| {
        if e.kind() == io::ErrorKind::PermissionDenied {
            anyhow::anyhow!(
                "{name}: the pipe exists: another fleetd is running, or another user made it first"
            )
        } else {
            anyhow::Error::new(e).context(format!("creating {name}"))
        }
    })
}

async fn prune_loop(sessions: Arc<Sessions>, mut shutdown: watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(PRUNE_EVERY);
    loop {
        tokio::select! {
            () = stopped(&mut shutdown) => return,
            _ = tick.tick() => {
                let sessions = Arc::clone(&sessions);
                let _ = tokio::task::spawn_blocking(move || sessions.prune(unix_now())).await;
            }
        }
    }
}

async fn sweep_loop(leases: Arc<Leases>, mut shutdown: watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(SWEEP_EVERY);
    loop {
        tokio::select! {
            () = stopped(&mut shutdown) => return,
            _ = tick.tick() => {
                let leases = Arc::clone(&leases);
                let _ = tokio::task::spawn_blocking(move || leases.sweep(Instant::now())).await;
            }
        }
    }
}

/// Who is on the other end, for the audit log and the lease limits.
#[derive(Debug, Clone)]
enum Peer {
    /// A local peer, fleetd's own user: by its uid, or on Windows by its process id. `client`
    /// is the name an ssh relay's pinned command gave its key.
    Unix {
        id: u32,
        client: Option<ClientName>,
    },
    Tls(tls::Identity),
}

/// How a local peer's id is logged.
#[cfg(unix)]
const LOCAL_ID: &str = "unix uid";
#[cfg(windows)]
const LOCAL_ID: &str = "pipe pid";

impl Peer {
    /// The client as lease limits and `allow_clients` count it: `unix`, `ssh:<name>` or
    /// `tls:<common name>`. Each is authenticated: a unix peer is fleetd's own user, who
    /// already controls it, and a certificate chains to the CA.
    fn client_id(&self) -> String {
        match self {
            Self::Unix { client: None, .. } => "unix".to_owned(),
            Self::Unix {
                client: Some(name), ..
            } => format!("ssh:{name}"),
            Self::Tls(id) => format!("tls:{}", id.common_name),
        }
    }
}

impl fmt::Display for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unix { id, client: None } => write!(f, "{LOCAL_ID} {id}"),
            Self::Unix {
                id,
                client: Some(name),
            } => write!(f, "{LOCAL_ID} {id} relaying ssh:{name}"),
            Self::Tls(id) => write!(f, "tls subject {:?} serial {}", id.subject, id.serial),
        }
    }
}

/// Only fleetd's own user may use the socket: that user already controls its agents, and
/// no one else should.
#[cfg(unix)]
pub(crate) fn peer_allowed(peer_uid: u32, own_uid: u32) -> bool {
    peer_uid == own_uid
}

struct TlsPolicy {
    acceptor: TlsAcceptor,
    per_ip: PerIp,
    /// One permit per tls connection, from accept to close.
    conns: Arc<Semaphore>,
    /// One permit per connection still in its TLS handshake or `Hello`.
    handshakes: Arc<Semaphore>,
}

struct Daemon {
    cfg: Arc<Config>,
    sessions: Arc<Sessions>,
    inventory: Arc<Inventory>,
    leases: Arc<Leases>,
    jobs: Arc<Jobs>,
    records: Arc<Records>,
    /// One permit per open `logs`, `wait` or `job_wait` stream, daemon-wide.
    streams: Arc<Semaphore>,
    /// Half of them, which tls clients take theirs from as well, so peers on the network can
    /// never leave local and ssh clients without one.
    tls_streams: Arc<Semaphore>,
    discovery: Arc<Discovery>,
    /// The latest scan and when it began. Held across a scan, so concurrent callers wait
    /// for it rather than start their own.
    discovered: tokio::sync::Mutex<Option<(Instant, Arc<Vec<Session>>)>>,
    /// One permit per unix connection, the ssh relay's included.
    conns: Arc<Semaphore>,
}

impl Daemon {
    async fn unix_loop(
        self: Arc<Self>,
        listener: LocalListener,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let mut conns = JoinSet::new();
        loop {
            tokio::select! {
                () = stopped(&mut shutdown) => return,
                Some(_) = conns.join_next(), if !conns.is_empty() => {}
                accepted = listener.accept() => match accepted {
                    #[cfg(unix)]
                    Ok((stream, _)) => {
                        conns.spawn(Arc::clone(&self).unix_conn(stream));
                    }
                    #[cfg(windows)]
                    Ok((stream, pid)) => {
                        conns.spawn(Arc::clone(&self).unix_conn(stream, pid));
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "unix accept failed");
                        tokio::time::sleep(ACCEPT_BACKOFF).await;
                    }
                },
            }
        }
    }

    #[cfg(unix)]
    async fn unix_conn(self: Arc<Self>, stream: UnixStream) {
        let uid = match stream.peer_cred() {
            Ok(cred) => cred.uid(),
            Err(e) => {
                tracing::warn!(error = %e, "could not read a unix peer's credentials");
                return;
            }
        };
        if !peer_allowed(uid, crate::os::own_uid()) {
            tracing::warn!(uid, "refused a unix peer of another user");
            return;
        }
        self.local_conn(stream, uid).await;
    }

    /// A pipe client whose process, by the id Windows recorded as it connected, is not fleetd's
    /// user's is closed before a frame is read, as a unix peer of another uid is. The pipe's
    /// DACL keeps other users out already; this holds should a DACL ever not.
    #[cfg(windows)]
    async fn unix_conn(self: Arc<Self>, stream: fleet_win::pipe::Stream, pid: u32) {
        let same = tokio::task::spawn_blocking(move || fleet_win::identity::same_user(pid)).await;
        if !matches!(same, Ok(true)) {
            tracing::warn!(pid, "refused a pipe client of another user");
            return;
        }
        self.local_conn(stream, pid).await;
    }

    async fn local_conn(self: Arc<Self>, stream: LocalStream, id: u32) {
        let mut conn = Connection::new(stream);
        let limit = self.cfg.handshake_timeout;
        let Ok(permit) = Arc::clone(&self.conns).try_acquire_owned() else {
            let _ = tokio::time::timeout(
                limit,
                refuse(&mut conn, ErrorCode::Busy, "fleetd is at max_connections"),
            )
            .await;
            return;
        };
        let Ok(Some(hello)) =
            tokio::time::timeout(limit, handshake(&mut conn, self.cfg.unix.max_role)).await
        else {
            return;
        };
        let peer = Peer::Unix {
            id,
            client: hello.client.clone(),
        };
        self.serve(conn, hello, peer, permit).await;
    }

    async fn tls_loop(
        self: Arc<Self>,
        listener: TcpListener,
        policy: TlsPolicy,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let policy = Arc::new(policy);
        let mut conns = JoinSet::new();
        loop {
            tokio::select! {
                () = stopped(&mut shutdown) => return,
                Some(_) = conns.join_next(), if !conns.is_empty() => {}
                accepted = listener.accept() => match accepted {
                    Ok((tcp, addr)) => {
                        let ip = addr.ip().to_canonical();
                        let allow = &self.cfg.tls.as_ref().map_or(&[][..], |t| &t.allow_cidrs[..]);
                        if !allow.is_empty() && !allow.iter().any(|net| net.contains(&ip)) {
                            tracing::debug!(%ip, "refused a peer outside allow_cidrs");
                            continue;
                        }
                        let Ok(permit) = Arc::clone(&policy.conns).try_acquire_owned() else {
                            tracing::debug!(%ip, "refused a tls peer over tls.max_connections");
                            continue;
                        };
                        let Ok(handshaking) = Arc::clone(&policy.handshakes).try_acquire_owned()
                        else {
                            tracing::debug!(%ip, "refused a tls peer over tls.max_handshakes");
                            continue;
                        };
                        let Some(slot) = policy.per_ip.acquire(ip) else {
                            tracing::debug!(%ip, "refused a tls peer over max_connections_per_ip");
                            continue;
                        };
                        let this = Arc::clone(&self);
                        let policy = Arc::clone(&policy);
                        conns.spawn(async move {
                            let _slot = slot;
                            let _ = tcp.set_nodelay(true);
                            this.tls_conn(tcp, &policy.acceptor, permit, handshaking).await;
                        });
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "tcp accept failed");
                        tokio::time::sleep(ACCEPT_BACKOFF).await;
                    }
                },
            }
        }
    }

    async fn tls_conn(
        self: Arc<Self>,
        tcp: tokio::net::TcpStream,
        acceptor: &TlsAcceptor,
        permit: OwnedSemaphorePermit,
        handshaking: OwnedSemaphorePermit,
    ) {
        let Some(tls_cfg) = self.cfg.tls.as_ref() else {
            return;
        };
        let revoked = &tls_cfg.revoked_serials;
        let setup = async {
            let stream = match acceptor.accept(tcp).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::debug!(error = %e, "tls handshake failed");
                    return None;
                }
            };
            let identity = stream
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|c| c.first())
                .ok_or("no client certificate")
                .and_then(|leaf| tls::identify(leaf, revoked));
            let mut conn = Connection::new(stream);
            match identity {
                Ok(id) => {
                    let hello = handshake(&mut conn, id.role).await?;
                    Some((conn, hello, id))
                }
                Err(why) => {
                    tracing::info!(reason = why, "refused a tls client certificate");
                    refuse(&mut conn, ErrorCode::Unauthorized, why).await;
                    None
                }
            }
        };
        let setup = tokio::time::timeout(self.cfg.handshake_timeout, setup).await;
        drop(handshaking);
        if let Ok(Some((conn, hello, id))) = setup {
            self.serve(conn, hello, Peer::Tls(id), permit).await;
        }
    }

    /// The request loop for a client whose hello, its role the one granted, is `hello`.
    /// `_permit` holds the connection's place in its transport's budget.
    async fn serve<T: AsyncRead + AsyncWrite + Unpin>(
        self: Arc<Self>,
        mut conn: Connection<T>,
        hello: Hello,
        peer: Peer,
        permit: OwnedSemaphorePermit,
    ) {
        let Hello { role, revision, .. } = hello;
        if revision >= LEASE_REVISION {
            return self.serve_mux(conn, role, revision, peer, permit).await;
        }
        let _permit = permit;
        let peer = &peer;
        let idle = self.cfg.idle_timeout;
        loop {
            let req = match tokio::time::timeout(idle, conn.recv::<Request>()).await {
                Err(_) | Ok(Ok(None)) => return,
                Ok(Err(e)) => {
                    fail(&mut conn, &e, idle).await;
                    return;
                }
                Ok(Ok(Some(req))) => req,
            };
            let id = req.id.get();
            if !role.permits(req.body.op()) {
                let refused = Response::error(
                    id,
                    ErrorCode::Unauthorized,
                    format!("the {role} role does not permit this request"),
                );
                if !send(&mut conn, &refused, idle).await {
                    return;
                }
                continue;
            }
            let ok = match req.body {
                RequestBody::Status {} => {
                    let body = ResponseBody::Status(Box::new(self.status(revision)));
                    send(&mut conn, &Response { id, body }, idle).await
                }
                RequestBody::Sessions {} => {
                    let body = ResponseBody::sessions(self.session_list().await);
                    send(&mut conn, &Response { id, body }, idle).await
                }
                RequestBody::Dispatch(spec) => {
                    let body = match self.dispatch(spec, peer).await {
                        Ok(session) => ResponseBody::Dispatched { session },
                        Err(e) => ResponseBody::Error(e),
                    };
                    send(&mut conn, &Response { id, body }, idle).await
                }
                RequestBody::Cancel { session } => {
                    let body = match self.cancel(&session, peer).await {
                        Ok(()) => ResponseBody::Cancelled { session },
                        Err(e) => ResponseBody::Error(e),
                    };
                    send(&mut conn, &Response { id, body }, idle).await
                }
                RequestBody::Logs {
                    session,
                    lines,
                    follow,
                } => {
                    self.stream(
                        &mut conn,
                        id,
                        peer,
                        session,
                        Start::Tail(lines.get()),
                        follow,
                    )
                    .await
                }
                RequestBody::Wait { session } => {
                    self.stream(&mut conn, id, peer, session, Start::Beginning, true)
                        .await
                }
                // A client that names an earlier revision has no such request; only a broken
                // one sends it.
                other => {
                    let refused = Response::error(
                        id,
                        ErrorCode::BadRequest,
                        format!(
                            "the {:?} request needs protocol revision {LEASE_REVISION}",
                            other.op()
                        ),
                    );
                    send(&mut conn, &refused, idle).await
                }
            };
            if !ok {
                return;
            }
        }
    }

    /// The request loop for a client at revision 2 or later: requests are answered
    /// concurrently and their frames interleave, each carrying its request's id, so one
    /// connection carries a holder's waits, renewals and releases at once. A frame that does
    /// not decode still ends the connection. `idle_timeout_s` applies only while nothing is in
    /// progress; closing the connection ends every request on it, and with them any waiter.
    async fn serve_mux<T: AsyncRead + AsyncWrite + Unpin>(
        self: Arc<Self>,
        mut conn: Connection<T>,
        role: Role,
        revision: u32,
        peer: Peer,
        _permit: OwnedSemaphorePermit,
    ) {
        let idle = self.cfg.idle_timeout;
        let peer = Arc::new(peer);
        let (tx, mut rx) = mpsc::channel::<Response>(MAX_IN_FLIGHT);
        let mut tasks = JoinSet::new();
        let conn_streams = Arc::new(Semaphore::new(MAX_STREAMS_PER_CONN));
        loop {
            let quiet = tasks.is_empty();
            let next = async {
                if quiet {
                    tokio::time::timeout(idle, conn.recv::<Request>())
                        .await
                        .ok()
                } else {
                    Some(conn.recv::<Request>().await)
                }
            };
            tokio::select! {
                Some(resp) = rx.recv() => {
                    if !send(&mut conn, &resp, idle).await {
                        return;
                    }
                }
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
                frame = next => {
                    let req = match frame {
                        None | Some(Ok(None)) => return,
                        Some(Err(e)) => {
                            fail(&mut conn, &e, idle).await;
                            return;
                        }
                        Some(Ok(Some(req))) => req,
                    };
                    let id = req.id.get();
                    let refused = if !role.permits(req.body.op()) {
                        Some(Response::error(
                            id,
                            ErrorCode::Unauthorized,
                            format!("the {role} role does not permit this request"),
                        ))
                    } else if tasks.len() >= MAX_IN_FLIGHT {
                        Some(Response::error(
                            id,
                            ErrorCode::Busy,
                            format!("{MAX_IN_FLIGHT} requests are in progress on this connection"),
                        ))
                    } else {
                        None
                    };
                    let streams = if refused.is_none() && opens_stream(&req.body) {
                        match self.stream_permits(Some(&conn_streams), &peer) {
                            Ok(permits) => Some(permits),
                            Err(e) => {
                                if !send(&mut conn, &Response { id, body: ResponseBody::Error(e) }, idle).await {
                                    return;
                                }
                                continue;
                            }
                        }
                    } else {
                        None
                    };
                    if let Some(refused) = refused {
                        if !send(&mut conn, &refused, idle).await {
                            return;
                        }
                        continue;
                    }
                    let this = Arc::clone(&self);
                    let reply = Reply { id, tx: tx.clone() };
                    let peer = Arc::clone(&peer);
                    tasks.spawn(async move {
                        let _streams = streams;
                        this.answer(req.body, role, revision, &peer, reply).await;
                    });
                }
            }
        }
    }

    /// Answers one request of a multiplexed connection.
    async fn answer(
        &self,
        body: RequestBody,
        role: Role,
        revision: u32,
        peer: &Peer,
        reply: Reply,
    ) {
        let single = match body {
            RequestBody::Status {} => ResponseBody::Status(Box::new(self.status(revision))),
            RequestBody::Sessions {} => ResponseBody::sessions(self.session_list().await),
            RequestBody::Dispatch(spec) => match self.dispatch(spec, peer).await {
                Ok(session) => ResponseBody::Dispatched { session },
                Err(e) => ResponseBody::Error(e),
            },
            RequestBody::Cancel { session } => match self.cancel(&session, peer).await {
                Ok(()) => ResponseBody::Cancelled { session },
                Err(e) => ResponseBody::Error(e),
            },
            RequestBody::Logs {
                session,
                lines,
                follow,
            } => {
                return self
                    .stream_to(reply, session, Start::Tail(lines.get()), follow)
                    .await;
            }
            RequestBody::Wait { session } => {
                return self.stream_to(reply, session, Start::Beginning, true).await;
            }
            RequestBody::Leases {} => {
                let leases = Arc::clone(&self.leases);
                let full = role >= Role::Lease;
                match tokio::task::spawn_blocking(move || leases.list(full, Instant::now())).await {
                    Ok((resources, leases)) => ResponseBody::Leases { resources, leases },
                    Err(_) => ResponseBody::Error(lost()),
                }
            }
            RequestBody::LeaseAcquire(spec) => return self.acquire(spec, peer, reply).await,
            RequestBody::LeaseRenew {
                lease,
                token,
                group,
            } => {
                let leases = Arc::clone(&self.leases);
                let id = lease.clone();
                let renewed = tokio::task::spawn_blocking(move || {
                    leases.renew(&id, &token, group, Instant::now())
                })
                .await
                .unwrap_or_else(|_| Err(lost()));
                match renewed {
                    Ok((expires_at, ttl_s)) => ResponseBody::Renewed {
                        lease,
                        expires_at,
                        ttl_s,
                    },
                    Err(e) => ResponseBody::Error(e),
                }
            }
            RequestBody::LeaseRelease { lease, token } => {
                let leases = Arc::clone(&self.leases);
                let id = lease.clone();
                let released = tokio::task::spawn_blocking(move || {
                    leases.release(&id, &token, Instant::now())
                })
                .await
                .unwrap_or_else(|_| Err(lost()));
                match released {
                    Ok(()) => {
                        tracing::info!(%peer, %lease, "released");
                        ResponseBody::Released { lease }
                    }
                    Err(e) => ResponseBody::Error(e),
                }
            }
            RequestBody::Jobs {}
            | RequestBody::JobSubmit(_)
            | RequestBody::JobStatus { .. }
            | RequestBody::JobWait { .. }
            | RequestBody::JobCancel { .. }
                if !self.jobs.enabled() =>
            {
                ResponseBody::Error(WireError::new(
                    ErrorCode::NotSupported,
                    "this fleetd runs no jobs",
                ))
            }
            RequestBody::Jobs {} => ResponseBody::Jobs {
                jobs: self.jobs.list(role >= Role::Lease),
            },
            RequestBody::JobSubmit(spec) => {
                let jobs = Arc::clone(&self.jobs);
                let client = peer.client_id();
                let runner = spec.runner.clone();
                let submitted = tokio::task::spawn_blocking(move || jobs.submit(spec, &client))
                    .await
                    .unwrap_or_else(|_| Err(lost()));
                match submitted {
                    Ok((job, token)) => {
                        tracing::info!(%peer, %runner, %job, "job submitted");
                        ResponseBody::Submitted { job, token }
                    }
                    Err(e) => {
                        tracing::info!(%peer, %runner, code = %e.code, reason = %e.message, "job refused");
                        ResponseBody::Error(e)
                    }
                }
            }
            RequestBody::JobStatus { job } => match self.jobs.info(&job, role >= Role::Lease) {
                Some(info) => ResponseBody::Job(info),
                None => ResponseBody::Error(WireError::new(ErrorCode::NotFound, "no such job")),
            },
            RequestBody::JobWait { job } => {
                let (tx, mut rx) = mpsc::channel(4);
                let _producer = AbortOnDrop(tokio::spawn({
                    let jobs = Arc::clone(&self.jobs);
                    async move { jobs.wait(job, tx).await }
                }));
                while let Some(body) = rx.recv().await {
                    let last = matches!(body, ResponseBody::JobEnd(_) | ResponseBody::Error(_));
                    if !reply.send(body).await || last {
                        return;
                    }
                }
                return;
            }
            RequestBody::JobCancel { job, token } => match self.jobs.cancel(&job, &token) {
                Ok(()) => {
                    tracing::info!(%peer, %job, "job cancelled");
                    ResponseBody::JobCancelled { job }
                }
                Err(e) => ResponseBody::Error(e),
            },
            RequestBody::Records { .. } if !self.records.enabled() => ResponseBody::Error(
                WireError::new(ErrorCode::NotSupported, "this fleetd keeps no records"),
            ),
            RequestBody::Records { since } => {
                let records = Arc::clone(&self.records);
                match tokio::task::spawn_blocking(move || records.read(since)).await {
                    Ok(samples) => ResponseBody::Records { samples },
                    Err(_) => ResponseBody::Error(lost()),
                }
            }
        };
        reply.send(single).await;
    }

    /// Runs a `logs` or `wait` stream on a multiplexed connection.
    async fn stream_to(&self, reply: Reply, session: SessionId, start: Start, follow: bool) {
        if !self.sessions.contains(&session) {
            reply
                .send(ResponseBody::Error(self.not_dispatched(&session).await))
                .await;
            return;
        }
        let (tx, mut rx) = mpsc::channel(4);
        let _producer = AbortOnDrop(tokio::spawn(logs::produce(
            Arc::clone(&self.sessions),
            session,
            start,
            follow,
            tx,
        )));
        while let Some(body) = rx.recv().await {
            let last = matches!(body, ResponseBody::End { .. } | ResponseBody::Error(_));
            if !reply.send(body).await || last {
                return;
            }
        }
    }

    fn unsent(&self, grant: fleet_proto::Grant) -> Unsent {
        Unsent {
            leases: Arc::clone(&self.leases),
            grant: Some(grant),
        }
    }

    /// Runs a `lease_acquire`: a grant at once, or `waiting` frames every `keepalive_s` until
    /// a slot frees or `wait_s` passes. The waiter leaves the queue when this ends, as it does
    /// when the connection closes.
    async fn acquire(&self, spec: fleet_proto::AcquireSpec, peer: &Peer, reply: Reply) {
        let wait_for = Duration::from_secs(spec.wait_s.get().into());
        let leases = Arc::clone(&self.leases);
        let client = peer.client_id();
        // A grant is guarded from the moment it is made, so one whose request was abandoned
        // while it was being made is given back too.
        let got = tokio::task::spawn_blocking(move || {
            let made = leases.acquire(spec, &client, Instant::now());
            made.map(|a| match a {
                Acquired::Granted(grant) => Got::Fresh(Unsent {
                    leases,
                    grant: Some(grant),
                }),
                Acquired::Again(grant) => Got::Again(grant),
                Acquired::Waiting(wait) => Got::Later(wait),
            })
        })
        .await
        .unwrap_or_else(|_| Err(lost()));
        let mut wait = match got {
            Ok(Got::Fresh(unsent)) => return hand_over(&reply, unsent).await,
            Ok(Got::Again(grant)) => {
                reply.send(ResponseBody::Granted(grant)).await;
                return;
            }
            Ok(Got::Later(wait)) => wait,
            Err(e) => {
                reply.send(ResponseBody::Error(e)).await;
                return;
            }
        };
        let deadline = tokio::time::sleep(wait_for);
        tokio::pin!(deadline);
        let keepalive = self.cfg.leases.keepalive;
        let mut beat = tokio::time::interval_at(tokio::time::Instant::now() + keepalive, keepalive);
        loop {
            tokio::select! {
                got = wait.granted() => {
                    match got {
                        Ok(grant) => hand_over(&reply, self.unsent(grant)).await,
                        Err(e) => drop(reply.send(ResponseBody::Error(e)).await),
                    }
                    return;
                }
                () = &mut deadline => {
                    // A grant made in the same instant is the holder's; otherwise it is busy.
                    let left = tokio::task::spawn_blocking(move || wait.give_up())
                        .await
                        .unwrap_or_else(|_| Some(Err(lost())));
                    match left {
                        Some(Ok(grant)) => hand_over(&reply, self.unsent(grant)).await,
                        Some(Err(e)) => drop(reply.send(ResponseBody::Error(e)).await),
                        None => drop(
                            reply
                                .send(ResponseBody::Error(WireError::new(
                                    ErrorCode::Busy,
                                    "no matching slot freed within wait_s",
                                )))
                                .await,
                        ),
                    }
                    return;
                }
                _ = beat.tick() => {
                    if !reply.send(ResponseBody::Waiting {}).await {
                        return;
                    }
                }
            }
        }
    }

    fn status(&self, revision: u32) -> StatusReport {
        StatusReport {
            device: self.inventory.device().clone().for_revision(revision),
            metrics: self.inventory.metrics(),
            adapters: self.sessions.adapter_infos(),
        }
    }

    /// Running sessions, then ended ones, each newest first.
    async fn session_list(&self) -> Vec<Session> {
        let mut all = self.sessions.list();
        all.extend(self.discover().await.iter().cloned());
        all.sort_by(|a, b| {
            b.state
                .is_running()
                .cmp(&a.state.is_running())
                .then(b.started_at.cmp(&a.started_at))
        });
        all
    }

    /// The discovered sessions, from a scan at most [`DISCOVERY_FRESH`] old.
    async fn discover(&self) -> Arc<Vec<Session>> {
        let mut latest = self.discovered.lock().await;
        if let Some((at, found)) = latest.as_ref()
            && at.elapsed() < DISCOVERY_FRESH
        {
            return Arc::clone(found);
        }
        let at = Instant::now();
        let skip = self.sessions.running_groups();
        let discovery = Arc::clone(&self.discovery);
        let found = Arc::new(
            tokio::task::spawn_blocking(move || discovery.scan(&skip))
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "discovery failed");
                    Vec::new()
                }),
        );
        *latest = Some((at, Arc::clone(&found)));
        found
    }

    /// Why a session fleetd did not dispatch cannot be streamed or cancelled.
    async fn not_dispatched(&self, id: &SessionId) -> WireError {
        let discovered =
            id.as_str().starts_with("p-") && self.discover().await.iter().any(|s| &s.id == id);
        if discovered {
            WireError::new(
                ErrorCode::Forbidden,
                "a discovered session has no log and cannot be cancelled",
            )
        } else {
            WireError::new(ErrorCode::NotFound, "no such session")
        }
    }

    async fn dispatch(&self, spec: DispatchSpec, peer: &Peer) -> Result<SessionId, WireError> {
        let adapter = spec.adapter.clone();
        let model = spec.model.clone();
        let result = self.sessions.dispatch(spec).await;
        match &result {
            Ok(session) => tracing::info!(
                %peer, %adapter, model = ?model.as_ref().map(ModelName::as_str), %session,
                "dispatched"
            ),
            Err(e) => {
                tracing::info!(%peer, %adapter, code = %e.code, reason = %e.message, "dispatch refused");
            }
        }
        result
    }

    async fn cancel(&self, id: &SessionId, peer: &Peer) -> Result<(), WireError> {
        if self.sessions.cancel(id) {
            tracing::info!(%peer, session = %id, "cancelled");
            Ok(())
        } else {
            Err(self.not_dispatched(id).await)
        }
    }

    /// A stream's permits, its connection's, if it has a share of its own, and the daemon's,
    /// or why there is none.
    fn stream_permits(
        &self,
        conn: Option<&Arc<Semaphore>>,
        peer: &Peer,
    ) -> Result<Vec<OwnedSemaphorePermit>, WireError> {
        let busy = |what: &str| WireError::new(ErrorCode::Busy, what.to_owned());
        let mut permits = Vec::with_capacity(3);
        if let Some(conn) = conn {
            permits.push(
                Arc::clone(conn)
                    .try_acquire_owned()
                    .map_err(|_| busy("this connection has its most streams open"))?,
            );
        }
        if matches!(peer, Peer::Tls(_)) {
            permits.push(
                Arc::clone(&self.tls_streams)
                    .try_acquire_owned()
                    .map_err(|_| busy("tls clients have their share of fleetd's streams open"))?,
            );
        }
        permits.push(
            Arc::clone(&self.streams)
                .try_acquire_owned()
                .map_err(|_| busy("fleetd has its most streams open"))?,
        );
        Ok(permits)
    }

    /// Runs a `logs` or `wait` stream. A frame from the client while it runs breaks the
    /// protocol; the client closing ends the stream only. `false` if the connection is done.
    async fn stream<T: AsyncRead + AsyncWrite + Unpin>(
        &self,
        conn: &mut Connection<T>,
        id: u64,
        peer: &Peer,
        session: SessionId,
        start: Start,
        follow: bool,
    ) -> bool {
        let idle = self.cfg.idle_timeout;
        let _permits = match self.stream_permits(None, peer) {
            Ok(p) => p,
            Err(e) => {
                let body = ResponseBody::Error(e);
                return send(conn, &Response { id, body }, idle).await;
            }
        };
        if !self.sessions.contains(&session) {
            let body = ResponseBody::Error(self.not_dispatched(&session).await);
            return send(conn, &Response { id, body }, idle).await;
        }
        // A small buffer, so a slow reader holds back the producer instead of growing memory.
        let (tx, mut rx) = mpsc::channel(4);
        let _producer = AbortOnDrop(tokio::spawn(logs::produce(
            Arc::clone(&self.sessions),
            session,
            start,
            follow,
            tx,
        )));
        loop {
            tokio::select! {
                body = rx.recv() => {
                    let Some(body) = body else { return false };
                    let last = matches!(body, ResponseBody::End { .. } | ResponseBody::Error(_));
                    if !send(conn, &Response { id, body }, idle).await {
                        return false;
                    }
                    if last {
                        return true;
                    }
                }
                frame = conn.recv::<serde::de::IgnoredAny>() => {
                    match frame {
                        Ok(Some(_)) => {
                            let e = Response::error(0, ErrorCode::BadRequest, "a request arrived while a stream was in progress");
                            send(conn, &e, idle).await;
                        }
                        Ok(None) => {}
                        Err(e) => fail(conn, &e, idle).await,
                    }
                    return false;
                }
            }
        }
    }
}

/// What an acquire's blocking half hands back.
enum Got {
    Fresh(Unsent),
    Again(fleet_proto::Grant),
    Later(crate::leases::Wait),
}

fn opens_stream(body: &RequestBody) -> bool {
    matches!(
        body,
        RequestBody::Logs { .. } | RequestBody::Wait { .. } | RequestBody::JobWait { .. }
    )
}

/// Raises the open-file limit to the hard limit, where the system allows it, and returns the
/// limit in force.
#[cfg(unix)]
fn raise_nofile() -> u64 {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let now = getrlimit(Resource::Nofile);
    let current = now.current.unwrap_or(u64::MAX);
    // macOS refuses a limit above OPEN_MAX even when the hard limit is unlimited.
    for want in [now.maximum.unwrap_or(1 << 20), 10_240] {
        if want <= current {
            break;
        }
        let raised = Rlimit {
            current: Some(want),
            maximum: now.maximum,
        };
        if setrlimit(Resource::Nofile, raised).is_ok() {
            return want;
        }
    }
    current
}

/// Windows has no open-file limit to raise; its handles run out only far past `max_streams`.
#[cfg(windows)]
fn raise_nofile() -> u64 {
    u64::MAX
}

/// A grant on its way to its client. Dropped before it is handed over, as when the
/// connection closes first, it is given back, so no slot is held for a client that is gone.
struct Unsent {
    leases: Arc<Leases>,
    grant: Option<fleet_proto::Grant>,
}

impl Drop for Unsent {
    fn drop(&mut self) {
        if let Some(g) = self.grant.take() {
            let leases = Arc::clone(&self.leases);
            drop(tokio::task::spawn_blocking(move || {
                let _ = leases.release(&g.lease, &g.token, Instant::now());
            }));
        }
    }
}

/// Sends the grant, giving it back if the connection is gone first.
async fn hand_over(reply: &Reply, mut unsent: Unsent) {
    let Some(grant) = unsent.grant.clone() else {
        return;
    };
    if reply.send(ResponseBody::Granted(grant)).await {
        unsent.grant = None;
    }
}

/// Where a multiplexed request's frames go: the connection's writer, which tags each with
/// the request's id.
struct Reply {
    id: u64,
    tx: mpsc::Sender<Response>,
}

impl Reply {
    /// `false` once the connection is gone.
    async fn send(&self, body: ResponseBody) -> bool {
        self.tx.send(Response { id: self.id, body }).await.is_ok()
    }
}

fn lost() -> WireError {
    WireError::new(ErrorCode::Internal, "the request's worker failed")
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Sends one frame within `limit`, so a peer that stops reading cannot hold a connection
/// open forever. `false` if the connection is done.
async fn send<T: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<T>,
    resp: &Response,
    limit: Duration,
) -> bool {
    matches!(
        tokio::time::timeout(limit, conn.send(resp)).await,
        Ok(Ok(()))
    )
}

/// Reports a connection-level fault with id 0, when there is a frame to send.
async fn fail<T: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<T>,
    e: &ProtoError,
    limit: Duration,
) {
    // The decoder's message can quote the frame, which may hold a prompt.
    let resp = match e {
        ProtoError::Decode(_) => {
            Response::error(0, ErrorCode::BadRequest, "the frame did not decode")
        }
        ProtoError::TooLarge => Response::error(0, ErrorCode::TooLarge, "the frame exceeds 1 MiB"),
        _ => return,
    };
    send(conn, &resp, limit).await;
}

/// The server side of the `Hello` exchange, reporting a failed one to the client where the
/// protocol says to: the client's hello with its role lowered to the grant, or `None` if the
/// connection is done.
pub(crate) async fn handshake<T: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<T>,
    max_role: Role,
) -> Option<Hello> {
    match conn.server_hello(max_role).await {
        Ok(hello) => Some(hello),
        Err(ProtoError::VersionMismatch { theirs, .. }) => {
            let msg = format!("fleetd speaks protocol {PROTOCOL_VERSION}, the client {theirs}");
            let _ = conn
                .send(&Response::error(0, ErrorCode::VersionMismatch, msg))
                .await;
            None
        }
        Err(e @ (ProtoError::Decode(_) | ProtoError::TooLarge)) => {
            if send_hello(conn, Role::Monitor).await {
                fail(conn, &e, Duration::MAX).await;
            }
            None
        }
        Err(_) => None,
    }
}

pub(crate) async fn send_hello<T: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<T>,
    role: Role,
) -> bool {
    conn.send(&Hello {
        protocol_version: PROTOCOL_VERSION,
        role,
        revision: PROTOCOL_REVISION,
        client: None,
    })
    .await
    .is_ok()
}

/// Completes the `Hello` exchange granting `monitor`, then refuses the connection with an
/// id-0 error, so the client can decode why.
pub(crate) async fn refuse<T: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Connection<T>,
    code: ErrorCode,
    message: &str,
) {
    if handshake(conn, Role::Monitor).await.is_some() {
        let _ = conn.send(&Response::error(0, code, message)).await;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn the_open_file_limit_is_raised_toward_the_hard_limit() {
        let before = rustix::process::getrlimit(rustix::process::Resource::Nofile);
        let now = raise_nofile();
        let after = rustix::process::getrlimit(rustix::process::Resource::Nofile);
        assert_eq!(after.current.unwrap_or(u64::MAX), now);
        assert!(after.current.is_none() || after.current >= before.current);
    }

    #[test]
    fn only_our_own_uid_may_connect() {
        assert!(peer_allowed(501, 501));
        assert!(!peer_allowed(0, 501));
        assert!(!peer_allowed(502, 501));
    }
}
