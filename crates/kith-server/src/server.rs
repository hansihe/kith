//! The protocol handlers and the app-facing server handle.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use iroh::EndpointId;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::protocol::{AcceptError, ProtocolHandler, RouterBuilder};
use kith_proto::close_code::{NOT_PAIRED, PROTOCOL_ERROR, SERVER_ERROR, UNAVAILABLE};
use kith_proto::{
    ALPN, ExposedLabel, InviteToken, PAIR_ALPN, PairError, PairRequest, PairResponse, StreamHeader,
    Welcome, read_frame, write_frame,
};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tracing::{debug, info, warn};

use crate::proxy::forward;
use crate::store::{ClientRecord, Store, now};
use crate::stream::{ClientInfo, KithListener, KithStream};

/// How long a phone has to send a stream header, or its pairing request.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the pairing connection stays open after the reply, waiting for
/// the phone to close it. Closing first could lose the reply.
const PAIR_LINGER: Duration = Duration::from_secs(10);

/// Streams waiting for the app. When full, new streams wait (backpressure)
/// rather than pile up.
const STREAM_QUEUE: usize = 128;

/// Where [`KithServer::expose`] sends an exposed host's streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExposeTarget {
    /// Forwarded as raw bytes to a TCP server, usually on this machine (a
    /// dev server's port), as [`proxy_to_tcp`](crate::proxy_to_tcp) does.
    /// The target can't tell which phone a stream is from.
    Tcp(SocketAddr),
    /// To the server's own [`listener`](KithServer::listener), with the
    /// label in [`ClientInfo::exposed`]: the app serves it itself, and
    /// knows the phone.
    Listener,
}

impl From<SocketAddr> for ExposeTarget {
    fn from(addr: SocketAddr) -> Self {
        Self::Tcp(addr)
    }
}

/// Optional callbacks that let the app decide who gets in, on top of (or
/// instead of) the store's allowed list. All methods default to no-ops.
#[async_trait]
pub trait Hooks: Send + Sync + 'static {
    /// Called for every connection, before the store is asked.
    ///
    /// - `Some(true)`: let the phone in, whatever the store says.
    /// - `Some(false)`: keep it out, whatever the store says. This also
    ///   refuses its pairing attempts with [`PairError::Denied`], without
    ///   using up the invite.
    /// - `None`: use the store's allowed list.
    async fn authorize(&self, _client: EndpointId) -> Option<bool> {
        None
    }

    /// Called after a phone has redeemed an invite (also when an already
    /// paired phone redeems one again), e.g. to link it to a user account.
    /// The record is already in the store.
    async fn paired(&self, _client: &ClientRecord) {}
}

/// No hooks: the store decides.
impl Hooks for () {}

/// So an app can keep a handle to the hooks it gave the server.
#[async_trait]
impl<H: Hooks + ?Sized> Hooks for Arc<H> {
    async fn authorize(&self, client: EndpointId) -> Option<bool> {
        (**self).authorize(client).await
    }

    async fn paired(&self, client: &ClientRecord) {
        (**self).paired(client).await
    }
}

/// Server side of paired mode, plugged into the app's own iroh endpoint.
///
/// Cheap to clone; clones share everything.
///
/// The phone's id ([`ClientInfo`](crate::ClientInfo)) comes from the
/// transport, so it is attached to every request, like a cookie: check
/// `Origin` or `Sec-Fetch-Site` on state-changing requests as any web
/// app's CSRF protection would. The Kith app keeps other apps' pages from
/// reaching yours, but `kith socks` on a desktop lets any page in that
/// browser reach `.alt` hosts with the user's identity.
///
/// ```no_run
/// # async fn run(endpoint: iroh::Endpoint) -> anyhow::Result<()> {
/// use kith_server::{KithServer, MemoryStore};
///
/// let server = KithServer::new(MemoryStore::new());
/// let router = server.register(iroh::protocol::Router::builder(endpoint)).spawn();
/// let mut listener = server.listener().expect("taken once");
/// while let Some((stream, client)) = listener.accept().await {
///     // Serve `stream` (AsyncRead + AsyncWrite); `client.id` is verified.
/// }
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct KithServer {
    inner: Arc<Inner>,
}

struct Inner {
    store: Arc<dyn Store>,
    hooks: Arc<dyn Hooks>,
    streams: mpsc::Sender<(KithStream, ClientInfo)>,
    /// Until [`KithServer::listener`] takes it.
    listener: Mutex<Option<mpsc::Receiver<(KithStream, ClientInfo)>>>,
    /// Live connections on [`ALPN`], by `stable_id`, so removed phones can
    /// be disconnected.
    connections: Mutex<HashMap<usize, Connection>>,
    /// What [`KithServer::expose`] exposes, by label.
    exposed: Mutex<BTreeMap<ExposedLabel, ExposeTarget>>,
}

impl fmt::Debug for KithServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KithServer")
            .field("connections", &lock(&self.inner.connections).len())
            .field("exposed", &*lock(&self.inner.exposed))
            .finish_non_exhaustive()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl KithServer {
    /// A server whose allowed list is `store`.
    pub fn new(store: impl Store) -> Self {
        Self::with_hooks(store, ())
    }

    /// A server that asks `hooks` before the store.
    pub fn with_hooks(store: impl Store, hooks: impl Hooks) -> Self {
        let (tx, rx) = mpsc::channel(STREAM_QUEUE);
        Self {
            inner: Arc::new(Inner {
                store: Arc::new(store),
                hooks: Arc::new(hooks),
                streams: tx,
                listener: Mutex::new(Some(rx)),
                connections: Mutex::default(),
                exposed: Mutex::default(),
            }),
        }
    }

    pub fn store(&self) -> &dyn Store {
        &*self.inner.store
    }

    /// Handler for [`ALPN`] (normal traffic).
    pub fn protocol(&self) -> KithProtocol {
        KithProtocol(self.clone())
    }

    /// Handler for [`PAIR_ALPN`] (redeeming invites).
    pub fn pair_protocol(&self) -> PairProtocol {
        PairProtocol(self.clone())
    }

    /// Adds both handlers to a router. The router can carry other
    /// protocols too.
    pub fn register(&self, router: RouterBuilder) -> RouterBuilder {
        router
            .accept(ALPN, self.protocol())
            .accept(PAIR_ALPN, self.pair_protocol())
    }

    /// Where the streams of allowed phones arrive.
    ///
    /// There is one listener per server: `None` once it has been taken.
    /// Until it is taken, streams are refused (reset with
    /// [`UNAVAILABLE`]); the same happens after it is dropped.
    pub fn listener(&self) -> Option<KithListener> {
        let rx = lock(&self.inner.listener).take()?;
        Some(KithListener { rx })
    }

    /// Exposes `target` at `<label>-<this server's id>.alt`
    /// ([`ExposedLabel::host`]): a TCP server (a `SocketAddr` will do), whose
    /// streams are forwarded as raw bytes, or
    /// [`ExposeTarget::Listener`], whose streams come to the
    /// [`listener`](Self::listener) with [`ClientInfo::exposed`] set. Other
    /// labels' streams never reach the listener. Replaces what was exposed
    /// by `label` before, and returns it; streams already open keep going.
    ///
    /// The phones that may use the app may use what it exposes, with the
    /// same identity, but it is another site than the app's: it shares no
    /// cookies or storage with the app's pages. Phones reach it only
    /// through this server, as long as the server runs.
    ///
    /// The app's pages show it in a frame, from where its requests to the
    /// app go out with the phone's identity: serve the app behind
    /// [`cross_site_guard`](crate::cross_site_guard) (feature `axum`),
    /// which refuses them. The guard also covers what you serve as
    /// [`ExposeTarget::Listener`], letting only its own pages and the app's
    /// in.
    pub fn expose(
        &self,
        label: ExposedLabel,
        target: impl Into<ExposeTarget>,
    ) -> Option<ExposeTarget> {
        let target = target.into();
        info!(%label, ?target, "exposed");
        lock(&self.inner.exposed).insert(label, target)
    }

    /// Stops exposing what `label` names, and returns where it went. New
    /// streams for it are refused; open ones keep going.
    pub fn unexpose(&self, label: &ExposedLabel) -> Option<ExposeTarget> {
        let target = lock(&self.inner.exposed).remove(label);
        if target.is_some() {
            info!(%label, "no longer exposed");
        }
        target
    }

    /// What is exposed, by label.
    pub fn exposed(&self) -> Vec<(ExposedLabel, ExposeTarget)> {
        lock(&self.inner.exposed)
            .iter()
            .map(|(label, target)| (label.clone(), *target))
            .collect()
    }

    /// Removes a phone from the allowed list and closes its live
    /// connections with [`NOT_PAIRED`]. Returns whether it was on the list.
    ///
    /// Removing it through the store directly (e.g. from another process
    /// sharing a [`FileStore`](crate::FileStore)) only takes effect on its
    /// next connection, unless [`revalidate`](Self::revalidate) runs.
    pub async fn remove_client(&self, id: EndpointId) -> anyhow::Result<bool> {
        let removed = self.inner.store.remove_client(id).await?;
        let conns: Vec<_> = lock(&self.inner.connections)
            .values()
            .filter(|c| c.remote_id() == id)
            .cloned()
            .collect();
        for conn in conns {
            conn.close(NOT_PAIRED, b"removed");
        }
        Ok(removed)
    }

    /// Checks every live connection against the hooks and store again, and
    /// closes those that are no longer allowed. For when the allowed list
    /// was changed from outside this process. Reads the allowed list once
    /// ([`Store::list_clients`]), and not at all without connections.
    pub async fn revalidate(&self) -> anyhow::Result<()> {
        let conns: Vec<_> = lock(&self.inner.connections).values().cloned().collect();
        if conns.is_empty() {
            return Ok(());
        }
        let allowed: HashSet<EndpointId> = self
            .inner
            .store
            .list_clients()
            .await?
            .into_iter()
            .map(|c| c.id)
            .collect();
        for conn in conns {
            let id = conn.remote_id();
            let allowed = match self.inner.hooks.authorize(id).await {
                Some(allowed) => allowed,
                None => allowed.contains(&id),
            };
            if !allowed {
                info!(client = %conn.remote_id().fmt_short(), "no longer allowed, disconnecting");
                conn.close(NOT_PAIRED, b"removed");
            }
        }
        Ok(())
    }

    async fn authorize(&self, id: EndpointId) -> anyhow::Result<bool> {
        match self.inner.hooks.authorize(id).await {
            Some(allowed) => Ok(allowed),
            None => self.inner.store.is_allowed(id).await,
        }
    }

    async fn serve_connection(&self, conn: Connection) {
        let id = conn.remote_id();
        // Tracked before the check, so a removal racing with it still finds
        // the connection.
        let _tracked = Tracked::new(self, &conn);
        match self.authorize(id).await {
            Ok(true) => {}
            Ok(false) => {
                debug!(client = %id.fmt_short(), "not paired, closing");
                conn.close(NOT_PAIRED, b"not paired");
                return;
            }
            Err(e) => {
                warn!(client = %id.fmt_short(), "authorization failed: {e:#}");
                conn.close(SERVER_ERROR, b"server error");
                return;
            }
        }
        if let Err(e) = self.inner.store.record_seen(id, now()).await {
            warn!(client = %id.fmt_short(), "recording last seen failed: {e:#}");
        }
        if let Err(e) = send_welcome(&conn).await {
            debug!(client = %id.fmt_short(), "sending welcome failed: {e:#}");
            return;
        }
        debug!(client = %id.fmt_short(), "client connected");
        loop {
            match conn.accept_bi().await {
                Ok((send, recv)) => {
                    let server = self.clone();
                    tokio::spawn(async move { server.serve_stream(id, send, recv).await });
                }
                Err(reason) => {
                    debug!(client = %id.fmt_short(), %reason, "client disconnected");
                    return;
                }
            }
        }
    }

    async fn serve_stream(&self, id: EndpointId, mut send: SendStream, mut recv: RecvStream) {
        let header = match timeout(HEADER_TIMEOUT, read_header(&mut recv)).await {
            Ok(Ok(header)) => header,
            Ok(Err(e)) => {
                debug!(client = %id.fmt_short(), "bad stream header: {e:#}");
                KithStream::new(send, recv).abort(PROTOCOL_ERROR);
                return;
            }
            Err(_) => {
                debug!(client = %id.fmt_short(), "no stream header in time");
                send.reset(PROTOCOL_ERROR).ok();
                recv.stop(PROTOCOL_ERROR).ok();
                return;
            }
        };
        let stream = KithStream::new(send, recv);
        if let Some(label) = &header.exposed {
            if header.from.is_some() {
                // Only an app's own server exposes anything.
                debug!(client = %id.fmt_short(), "stream header with both exposed and from");
                stream.abort(PROTOCOL_ERROR);
                return;
            }
            let target = lock(&self.inner.exposed).get(label).copied();
            match target {
                None => {
                    debug!(client = %id.fmt_short(), %label, "nothing exposed by that label");
                    stream.abort(UNAVAILABLE);
                    return;
                }
                Some(ExposeTarget::Tcp(addr)) => {
                    match forward(stream, addr).await {
                        Ok((up, down)) => {
                            debug!(client = %id.fmt_short(), %label, up, down, "exposed stream done");
                        }
                        Err(e) => {
                            debug!(client = %id.fmt_short(), %label, "exposed stream failed: {e}");
                        }
                    }
                    return;
                }
                Some(ExposeTarget::Listener) => {}
            }
        }
        if lock(&self.inner.listener).is_some() {
            debug!("no listener taken yet, refusing stream");
            stream.abort(UNAVAILABLE);
            return;
        }
        let info = ClientInfo {
            id,
            from: header.from,
            exposed: header.exposed,
        };
        if let Err(mpsc::error::SendError((stream, _))) =
            self.inner.streams.send((stream, info)).await
        {
            debug!("listener dropped, refusing stream");
            stream.abort(UNAVAILABLE);
        }
    }

    async fn serve_pairing(&self, conn: Connection) {
        let id = conn.remote_id();
        match timeout(HEADER_TIMEOUT, self.pair_exchange(&conn, id)).await {
            Ok(Ok(())) => {
                // The phone closes once it has the reply.
                timeout(PAIR_LINGER, conn.closed()).await.ok();
            }
            Ok(Err(PairFailure::Protocol(e))) => {
                debug!(client = %id.fmt_short(), "pairing failed: {e:#}");
                conn.close(PROTOCOL_ERROR, b"protocol error");
            }
            Ok(Err(PairFailure::Server(e))) => {
                warn!(client = %id.fmt_short(), "pairing failed: {e:#}");
                conn.close(SERVER_ERROR, b"server error");
            }
            Err(_) => {
                debug!(client = %id.fmt_short(), "pairing timed out");
                conn.close(PROTOCOL_ERROR, b"timeout");
            }
        }
    }

    async fn pair_exchange(&self, conn: &Connection, id: EndpointId) -> Result<(), PairFailure> {
        let (mut send, mut recv) = conn.accept_bi().await.map_err(protocol)?;
        let request: PairRequest = read_frame(&mut recv).await.map_err(protocol)?;
        let outcome = self
            .redeem(id, &request.token)
            .await
            .map_err(PairFailure::Server)?;
        let response = PairResponse::from(outcome.map(|_| ()));
        write_frame(&mut send, &response).await.map_err(protocol)?;
        send.finish().map_err(protocol)?;
        Ok(())
    }

    async fn redeem(
        &self,
        id: EndpointId,
        token: &InviteToken,
    ) -> anyhow::Result<Result<ClientRecord, PairError>> {
        if self.inner.hooks.authorize(id).await == Some(false) {
            info!(client = %id.fmt_short(), "pairing denied by hook");
            return Ok(Err(PairError::Denied));
        }
        let outcome = self
            .inner
            .store
            .redeem_invite(token.hash(), id, now())
            .await?;
        match &outcome {
            Ok(record) => {
                info!(client = %id.fmt_short(), label = ?record.label, "paired");
                self.inner.hooks.paired(record).await;
            }
            Err(reason) => info!(client = %id.fmt_short(), %reason, "pairing refused"),
        }
        Ok(outcome)
    }
}

enum PairFailure {
    /// The phone misbehaved or went away.
    Protocol(anyhow::Error),
    /// Our store failed.
    Server(anyhow::Error),
}

fn protocol(e: impl Into<anyhow::Error>) -> PairFailure {
    PairFailure::Protocol(e.into())
}

async fn send_welcome(conn: &Connection) -> anyhow::Result<()> {
    let mut send = conn.open_uni().await?;
    let welcome = Welcome {
        exposes: true,
        ..Welcome::default()
    };
    write_frame(&mut send, &welcome).await?;
    send.finish()?;
    Ok(())
}

async fn read_header(recv: &mut RecvStream) -> anyhow::Result<StreamHeader> {
    Ok(read_frame(recv).await?)
}

/// Keeps a connection in [`Inner::connections`] while it is served.
struct Tracked {
    server: KithServer,
    key: usize,
}

impl Tracked {
    fn new(server: &KithServer, conn: &Connection) -> Self {
        let key = conn.stable_id();
        lock(&server.inner.connections).insert(key, conn.clone());
        Self {
            server: server.clone(),
            key,
        }
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        lock(&self.server.inner.connections).remove(&self.key);
    }
}

/// [`ProtocolHandler`] for [`ALPN`], from [`KithServer::protocol`].
#[derive(Debug, Clone)]
pub struct KithProtocol(KithServer);

impl ProtocolHandler for KithProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        self.0.serve_connection(connection).await;
        Ok(())
    }
}

/// [`ProtocolHandler`] for [`PAIR_ALPN`], from [`KithServer::pair_protocol`].
#[derive(Debug, Clone)]
pub struct PairProtocol(KithServer);

impl ProtocolHandler for PairProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        self.0.serve_pairing(connection).await;
        Ok(())
    }
}
