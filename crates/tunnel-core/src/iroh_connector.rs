//! Carries SOCKS connections to iroh endpoints.
//!
//! Every app is one iroh endpoint, reached at `<z-base-32 endpoint id>.alt`.
//! The hostname is derived from the key, so the browser origin (and with it
//! cookies, storage and service workers) is tied to the server's identity.
//! z-base-32 is the encoding pkarr uses; 52 characters fits a DNS label.
//!
//! The phone talks to each app from its own iroh endpoint, keyed with
//! [`derive_client_key`] from one master secret, so servers can't tell they
//! are talking to the same phone. Endpoints are created on first use and
//! closed again once they have been idle for a while.
//!
//! Two protocols, see [`Protocol`]: dumbpipe's (open mode, a connection per
//! stream) and Kith's paired mode (one long-lived connection per app, a
//! stream per browser connection).

use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use iroh::endpoint::{
    Builder, ConnectOptions, Connection, ConnectionError, RecvStream, SendStream, presets,
};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};
use kith_proto::close_code::NOT_PAIRED;
use kith_proto::{AddLink, OpenStreamError, PairClientError, StreamHeader, derive_client_key};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::OnceCell;
use tracing::{debug, info};

use crate::connector::{BoxStream, ConnectError, Connector, normalize_host};

/// ALPN of dumbpipe (`dumbpipe::ALPN`).
pub const DUMBPIPE_ALPN: &[u8] = b"DUMBPIPEV0";

/// Sent by the dialling side on every new dumbpipe stream
/// (`dumbpipe::HANDSHAKE`). QUIC only announces a stream to the peer once
/// data is sent on it, and an HTTP client may wait for the server to speak
/// first.
pub const DUMBPIPE_HANDSHAKE: [u8; 5] = *b"hello";

/// How long an endpoint with no open streams is kept before it is closed.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// How long establishing a connection to a server may take. iroh itself
/// keeps trying for about a minute when nobody answers; a server that is up
/// answers in well under a second directly, or a few seconds via a relay.
pub const DEFAULT_DIAL_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a finished stream keeps its connection open so the peer can
/// acknowledge the last bytes. Dropping the last handle closes the
/// connection immediately, which could otherwise lose data still in flight.
const LINGER: Duration = Duration::from_secs(5);

const TLD: &str = ".alt";

/// The hostname for an endpoint: `<z-base-32 id>.alt`.
pub fn host_for(id: EndpointId) -> String {
    format!("{}{TLD}", id.to_z32())
}

/// Parses a hostname produced by [`host_for`].
pub fn id_from_host(host: &str) -> Option<EndpointId> {
    let host = normalize_host(host);
    let label = host.strip_suffix(TLD)?;
    EndpointId::from_z32(label).ok()
}

/// What the remote endpoint speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// `dumbpipe listen-tcp`: no auth, one stream per connection, raw bytes
    /// to a single local port.
    Dumbpipe,
    /// Kith's paired mode ([`kith_proto::ALPN`]): one cached connection per
    /// app, a stream per browser connection. The phone must be on the
    /// server's allowed list, see [`IrohConnector::add_link`].
    Paired,
    /// Not known yet: the first connection offers both ALPNs and the server
    /// picks. What it picked is remembered for this target.
    Auto,
}

/// What [`IrohConnector::probe`] found out about a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// The server answered and lets this phone in (paired mode), or is an
    /// open (dumbpipe) server.
    Reachable,
    /// The server answered but doesn't know this phone.
    NotPaired,
    /// No usable answer, with a short reason.
    Unreachable(String),
}

impl From<DialError> for Probe {
    fn from(e: DialError) -> Self {
        match e {
            DialError::NotPaired => Self::NotPaired,
            DialError::Unreachable(e) | DialError::Other(e) => Self::Unreachable(e.to_string()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AddLinkError {
    #[error(transparent)]
    Pair(#[from] PairClientError),
    #[error("could not create an endpoint: {0:#}")]
    Endpoint(#[source] anyhow::Error),
}

type MakeBuilder = dyn Fn() -> Builder + Send + Sync;

/// Settings shared by every target.
struct Config {
    master: [u8; 32],
    make_builder: Box<MakeBuilder>,
    idle_timeout: Duration,
    dial_timeout: Duration,
}

/// Connects registered `*.alt` hosts to their endpoints. Unregistered hosts
/// are refused even if the label is a valid endpoint id.
pub struct IrohConnector {
    config: Arc<Config>,
    targets: Mutex<HashMap<EndpointId, Arc<Target>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl IrohConnector {
    /// A connector whose per-target endpoints come from `make_builder`. The
    /// connector sets each endpoint's secret key (derived from `master`)
    /// and binds it.
    ///
    /// `master` is the phone's identity: keep it secret, and keep it, since
    /// pairings are tied to the keys derived from it.
    pub fn new(
        master: [u8; 32],
        make_builder: impl Fn() -> Builder + Send + Sync + 'static,
    ) -> Self {
        Self {
            config: Arc::new(Config {
                master,
                make_builder: Box::new(make_builder),
                idle_timeout: DEFAULT_IDLE_TIMEOUT,
                dial_timeout: DEFAULT_DIAL_TIMEOUT,
            }),
            targets: Mutex::default(),
        }
    }

    /// [`new`](Self::new) with n0's defaults (relays, address lookup).
    pub fn with_n0(master: [u8; 32]) -> Self {
        Self::new(master, || Endpoint::builder(presets::N0))
    }

    /// How long a target's endpoint is kept without open streams before it
    /// is closed (and with it the cached connection). Default
    /// [`DEFAULT_IDLE_TIMEOUT`].
    ///
    /// # Panics
    ///
    /// If targets have been added already.
    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        Arc::get_mut(&mut self.config)
            .expect("config is only shared once targets exist")
            .idle_timeout = timeout;
        self
    }

    /// How long dialling a server may take before it counts as unreachable
    /// (connecting, plus the welcome in paired mode). Default
    /// [`DEFAULT_DIAL_TIMEOUT`].
    ///
    /// # Panics
    ///
    /// If targets have been added already.
    pub fn dial_timeout(mut self, timeout: Duration) -> Self {
        Arc::get_mut(&mut self.config)
            .expect("config is only shared once targets exist")
            .dial_timeout = timeout;
        self
    }

    /// The phone's identity towards `target`: what that server sees.
    pub fn client_id(&self, target: EndpointId) -> EndpointId {
        derive_client_key(&self.config.master, target).public()
    }

    /// Registers an endpoint and returns its hostname. Relay URLs and direct
    /// addresses in `addr` (e.g. from a ticket) are dial hints; with a bare
    /// id the endpoint's address lookup has to find it.
    ///
    /// Adding a target again updates its address and protocol; its endpoint
    /// (and a cached connection) is kept.
    pub fn add(&self, addr: impl Into<EndpointAddr>, protocol: Protocol) -> String {
        let addr = addr.into();
        let id = addr.id;
        let mut targets = lock(&self.targets);
        if let Some(target) = targets.get(&id) {
            let mut state = target.state();
            state.addr = addr;
            if state.protocol != protocol {
                state.protocol = protocol;
                state.learned = None;
            }
        } else {
            targets.insert(id, Target::new(self.config.clone(), addr, protocol));
        }
        host_for(id)
    }

    /// Adds an app from its link. With an invite, pairs first (from the
    /// endpoint this phone uses for that server) and registers it as
    /// [`Protocol::Paired`]; without one, registers it as
    /// [`Protocol::Auto`]. Returns the hostname.
    ///
    /// If pairing fails, a target that wasn't registered before stays
    /// unregistered.
    pub async fn add_link(&self, link: &AddLink) -> Result<String, AddLinkError> {
        let addr = link.addr().clone();
        let Some(token) = link.invite else {
            return Ok(self.add(addr, Protocol::Auto));
        };
        let id = addr.id;
        let existed = lock(&self.targets).contains_key(&id);
        let host = self.add(addr.clone(), Protocol::Paired);
        let target = self.target(&host).expect("just added");
        let result = async {
            let lease = target.lease().await.map_err(AddLinkError::Endpoint)?;
            kith_proto::pair(&lease.endpoint, addr, &token).await?;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => {
                info!(remote = %id.fmt_short(), "paired");
                Ok(host)
            }
            Err(e) => {
                if !existed {
                    self.remove(id);
                }
                Err(e)
            }
        }
    }

    /// Checks whether a server answers and lets this phone in, without
    /// opening a stream.
    ///
    /// For a registered server this uses its endpoint and cached
    /// connection: a live paired-mode connection answers at once, and a new
    /// one is kept for the streams that follow. `addr` is only used for a
    /// server that isn't registered (e.g. one about to be added); then a
    /// temporary endpoint with this phone's key for that server dials it
    /// (offering both protocols, like [`Protocol::Auto`]) and is closed
    /// again.
    ///
    /// Waits as long as dialling does; callers want a timeout.
    pub async fn probe(&self, addr: impl Into<EndpointAddr>) -> Probe {
        let addr = addr.into();
        let registered = lock(&self.targets).get(&addr.id).cloned();
        let Some(target) = registered else {
            let target = Target::new(self.config.clone(), addr, Protocol::Auto);
            let probe = target.probe().await;
            let endpoint = target.state().endpoint.take();
            if let Some((_, endpoint)) = endpoint {
                endpoint.close().await;
            }
            return probe;
        };
        target.probe().await
    }

    /// Unregisters an endpoint and closes this phone's endpoint for it.
    pub fn remove(&self, id: EndpointId) -> bool {
        let Some(target) = lock(&self.targets).remove(&id) else {
            return false;
        };
        let endpoint = {
            let mut state = target.state();
            state.session = None;
            state.endpoint.take()
        };
        if let Some((_, endpoint)) = endpoint
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            rt.spawn(async move { endpoint.close().await });
        }
        true
    }

    pub fn hosts(&self) -> Vec<String> {
        lock(&self.targets).keys().copied().map(host_for).collect()
    }

    /// The protocol used for `id`: as registered, or for
    /// [`Protocol::Auto`] what the server picked, once known.
    pub fn protocol(&self, id: EndpointId) -> Option<Protocol> {
        let target = lock(&self.targets).get(&id).cloned()?;
        Some(target.state().effective_protocol())
    }

    /// Tells every open endpoint that the network may have changed, so it
    /// rebinds its sockets and looks for new paths at once (see
    /// [`Endpoint::network_change`]). iroh can't see network changes itself
    /// on Android; the app forwards the system's callbacks here. Harmless
    /// when nothing changed. Returns how many endpoints were told.
    pub async fn network_change(&self) -> usize {
        let endpoints: Vec<Endpoint> = lock(&self.targets)
            .values()
            .filter_map(|t| t.state().endpoint.as_ref().map(|(_, e)| e.clone()))
            .collect();
        for endpoint in &endpoints {
            endpoint.network_change().await;
        }
        endpoints.len()
    }

    /// Closes every endpoint, waiting for peers to be told. Targets stay
    /// registered; using one again opens a new endpoint.
    pub async fn close(&self) {
        let endpoints: Vec<_> = lock(&self.targets)
            .values()
            .filter_map(|t| {
                let mut state = t.state();
                state.session = None;
                state.endpoint.take()
            })
            .collect();
        for (_, endpoint) in endpoints {
            endpoint.close().await;
        }
    }

    fn target(&self, host: &str) -> Option<Arc<Target>> {
        let id = id_from_host(host)?;
        lock(&self.targets).get(&id).cloned()
    }
}

#[async_trait]
impl Connector for IrohConnector {
    async fn connect(&self, host: &str, _port: u16) -> Result<BoxStream, ConnectError> {
        let target = self
            .target(host)
            .ok_or_else(|| ConnectError::UnknownHost(host.to_owned()))?;
        target.open().await
    }
}

/// One registered app, and this phone's endpoint for it.
struct Target {
    id: EndpointId,
    key: SecretKey,
    config: Arc<Config>,
    /// Held while an endpoint is created, so concurrent first uses create
    /// one.
    creating: tokio::sync::Mutex<()>,
    state: Mutex<TargetState>,
}

struct TargetState {
    addr: EndpointAddr,
    protocol: Protocol,
    /// For [`Protocol::Auto`]: what the server picked last time.
    learned: Option<Protocol>,
    /// With a generation, so an idle timer only closes the endpoint it was
    /// started for.
    endpoint: Option<(u64, Endpoint)>,
    generation: u64,
    /// Leases out: streams open or being opened.
    active: usize,
    last_used: Instant,
    /// The paired-mode connection: cached once established, shared while
    /// being established.
    session: Option<Arc<Session>>,
}

impl TargetState {
    fn effective_protocol(&self) -> Protocol {
        match self.protocol {
            Protocol::Auto => self.learned.unwrap_or(Protocol::Auto),
            p => p,
        }
    }
}

/// One connection attempt and its outcome. Everyone who wants a connection
/// while it is in flight awaits the same attempt, so a page load opening
/// many connections at once dials once.
type Session = OnceCell<Result<Dialed, DialError>>;

#[derive(Clone)]
enum Dialed {
    /// Ready for streams.
    Kith(Connection),
    /// [`Protocol::Auto`] found a dumbpipe server. dumbpipe takes one
    /// stream per connection, so whoever takes this connection first uses
    /// it; everyone else dials their own.
    Dumbpipe(Arc<Mutex<Option<Connection>>>),
}

/// [`ConnectError`] is not `Clone`, but a shared attempt's error goes to
/// every waiter.
#[derive(Debug, Clone)]
enum DialError {
    NotPaired,
    Unreachable(Arc<anyhow::Error>),
    Other(Arc<anyhow::Error>),
}

impl From<kith_proto::ConnectError> for DialError {
    fn from(e: kith_proto::ConnectError) -> Self {
        use kith_proto::ConnectError as E;
        match e {
            E::NotPaired => Self::NotPaired,
            E::Unreachable(_) | E::Connection(_) | E::Timeout => {
                Self::Unreachable(Arc::new(e.into()))
            }
            E::Protocol(_) => Self::Other(Arc::new(e.into())),
        }
    }
}

impl From<DialError> for ConnectError {
    fn from(e: DialError) -> Self {
        match e {
            DialError::NotPaired => Self::NotPaired,
            DialError::Unreachable(e) => Self::Unreachable(anyhow::anyhow!("{e:#}")),
            DialError::Other(e) => Self::Other(anyhow::anyhow!("{e:#}")),
        }
    }
}

impl Target {
    fn new(config: Arc<Config>, addr: EndpointAddr, protocol: Protocol) -> Arc<Self> {
        let id = addr.id;
        Arc::new(Self {
            id,
            key: derive_client_key(&config.master, id),
            config,
            creating: tokio::sync::Mutex::new(()),
            state: Mutex::new(TargetState {
                addr,
                protocol,
                learned: None,
                endpoint: None,
                generation: 0,
                active: 0,
                last_used: Instant::now(),
                session: None,
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, TargetState> {
        lock(&self.state)
    }

    async fn open(self: &Arc<Self>) -> Result<BoxStream, ConnectError> {
        let lease = self.lease().await.map_err(ConnectError::Other)?;
        let (addr, protocol) = {
            let state = self.state();
            (state.addr.clone(), state.effective_protocol())
        };
        let result = match protocol {
            Protocol::Dumbpipe => {
                dumbpipe_stream(lease, addr, None, Instant::now(), self.config.dial_timeout).await
            }
            Protocol::Paired | Protocol::Auto => self.kith_stream(lease, addr, protocol).await,
        };
        if result.is_err() {
            // The server may have changed modes: ask it again next time.
            self.state().learned = None;
        }
        result
    }

    /// See [`IrohConnector::probe`].
    async fn probe(self: &Arc<Self>) -> Probe {
        let lease = match self.lease().await {
            Ok(lease) => lease,
            Err(e) => return Probe::Unreachable(format!("no endpoint: {e}")),
        };
        let (addr, protocol) = {
            let state = self.state();
            (state.addr.clone(), state.effective_protocol())
        };
        let probe = if protocol == Protocol::Dumbpipe {
            // Open mode lets anyone in: a connection is all there is to check.
            match connect_dumbpipe(&lease.endpoint, addr, self.config.dial_timeout).await {
                Ok(conn) => {
                    conn.close(0u8.into(), b"probe");
                    Probe::Reachable
                }
                Err(e) => Probe::Unreachable(e.to_string()),
            }
        } else {
            let session = self.session();
            let dialed = session
                .get_or_init(|| self.dial(&lease.endpoint, addr, protocol))
                .await
                .clone();
            match dialed {
                // Kept: the next stream uses it.
                Ok(Dialed::Kith(_)) => Probe::Reachable,
                Ok(Dialed::Dumbpipe(conn)) => {
                    // One stream per connection, and this one has no use.
                    self.forget(&session);
                    if let Some(conn) = lock(&conn).take() {
                        conn.close(0u8.into(), b"probe");
                    }
                    Probe::Reachable
                }
                Err(e) => {
                    self.forget(&session);
                    e.into()
                }
            }
        };
        debug!(remote = %self.id.fmt_short(), ?probe, "probed");
        probe
    }

    /// Takes a lease on this target's endpoint, creating the endpoint if
    /// there is none. While any lease is out, the endpoint stays open.
    async fn lease(self: &Arc<Self>) -> anyhow::Result<Lease> {
        if let Some(lease) = self.try_lease() {
            return Ok(lease);
        }
        let _creating = self.creating.lock().await;
        if let Some(lease) = self.try_lease() {
            return Ok(lease);
        }
        let endpoint = (self.config.make_builder)()
            .secret_key(self.key.clone())
            .bind()
            .await?;
        debug!(
            remote = %self.id.fmt_short(),
            me = %endpoint.id().fmt_short(),
            "endpoint created"
        );
        let generation = {
            let mut state = self.state();
            state.generation += 1;
            state.endpoint = Some((state.generation, endpoint.clone()));
            state.session = None;
            state.active += 1;
            state.generation
        };
        tokio::spawn(close_when_idle(
            Arc::downgrade(self),
            generation,
            self.config.idle_timeout,
        ));
        Ok(Lease {
            target: self.clone(),
            endpoint,
        })
    }

    fn try_lease(self: &Arc<Self>) -> Option<Lease> {
        let mut state = self.state();
        let endpoint = match &state.endpoint {
            Some((_, endpoint)) if !endpoint.is_closed() => endpoint.clone(),
            _ => return None,
        };
        state.active += 1;
        Some(Lease {
            target: self.clone(),
            endpoint,
        })
    }

    /// A stream on the cached paired-mode connection. A connection that
    /// turns out to be dead is replaced once, transparently.
    async fn kith_stream(
        &self,
        lease: Lease,
        addr: EndpointAddr,
        protocol: Protocol,
    ) -> Result<BoxStream, ConnectError> {
        let started = Instant::now();
        let mut retried = false;
        loop {
            let session = self.session();
            let dialed = session
                .get_or_init(|| self.dial(&lease.endpoint, addr.clone(), protocol))
                .await
                .clone();
            let conn = match dialed {
                Ok(Dialed::Kith(conn)) => conn,
                Ok(Dialed::Dumbpipe(conn)) => {
                    self.forget(&session);
                    let conn = lock(&conn).take();
                    // `started` covers the dial that found dumbpipe.
                    let timeout = self.config.dial_timeout;
                    return dumbpipe_stream(lease, addr, conn, started, timeout).await;
                }
                Err(e) => {
                    self.forget(&session);
                    return Err(e.into());
                }
            };
            match kith_proto::open_stream(&conn, &StreamHeader::default()).await {
                Ok((send, recv)) => {
                    debug!(
                        remote = %self.id.fmt_short(),
                        connect_ms = started.elapsed().as_millis() as u64,
                        path = %selected_path(&conn),
                        "kith stream open"
                    );
                    return Ok(Box::new(IrohStream::new(send, recv, conn, lease)));
                }
                Err(e) if !retried && is_connection_lost(&e) => {
                    debug!(remote = %self.id.fmt_short(), "connection lost ({e}), reconnecting");
                    self.forget(&session);
                    retried = true;
                }
                Err(e) => {
                    self.forget(&session);
                    return Err(match conn.close_reason() {
                        Some(reason) => closed_error(reason),
                        None => ConnectError::Other(e.into()),
                    });
                }
            }
        }
    }

    /// The current connection attempt, or a new one if there is none or
    /// the last one failed or has since closed.
    fn session(&self) -> Arc<Session> {
        let mut state = self.state();
        let usable = state.session.as_ref().is_some_and(|s| match s.get() {
            None => true,
            Some(Ok(Dialed::Kith(conn))) => conn.close_reason().is_none(),
            Some(_) => false,
        });
        if !usable {
            state.session = Some(Arc::default());
        }
        state.session.clone().expect("just set")
    }

    /// Drops `session` unless someone already replaced it.
    fn forget(&self, session: &Arc<Session>) {
        let mut state = self.state();
        if state
            .session
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(s, session))
        {
            state.session = None;
        }
    }

    /// [`dial_once`](Self::dial_once), giving up after the dial timeout.
    async fn dial(
        &self,
        endpoint: &Endpoint,
        addr: EndpointAddr,
        protocol: Protocol,
    ) -> Result<Dialed, DialError> {
        let timeout = self.config.dial_timeout;
        match tokio::time::timeout(timeout, self.dial_once(endpoint, addr, protocol)).await {
            Ok(result) => result,
            Err(_) => Err(DialError::Unreachable(Arc::new(anyhow::anyhow!(
                "no answer within {}s",
                timeout.as_secs_f32()
            )))),
        }
    }

    async fn dial_once(
        &self,
        endpoint: &Endpoint,
        addr: EndpointAddr,
        protocol: Protocol,
    ) -> Result<Dialed, DialError> {
        if protocol == Protocol::Paired {
            return Ok(Dialed::Kith(kith_proto::connect(endpoint, addr).await?));
        }
        // One attempt offering both; the server picks.
        let options = ConnectOptions::new().with_additional_alpns(vec![DUMBPIPE_ALPN.to_vec()]);
        let conn = async {
            let connecting = endpoint
                .connect_with_opts(addr, kith_proto::ALPN, options)
                .await?;
            Ok::<_, iroh::endpoint::ConnectError>(connecting.await?)
        }
        .await
        .map_err(kith_proto::ConnectError::from)?;
        let picked = if conn.alpn() == kith_proto::ALPN {
            Protocol::Paired
        } else if conn.alpn() == DUMBPIPE_ALPN {
            Protocol::Dumbpipe
        } else {
            let alpn = String::from_utf8_lossy(conn.alpn()).into_owned();
            conn.close(0u8.into(), b"unexpected ALPN");
            return Err(DialError::Other(Arc::new(anyhow::anyhow!(
                "server picked unknown ALPN {alpn:?}"
            ))));
        };
        debug!(remote = %self.id.fmt_short(), ?picked, "server picked protocol");
        self.state().learned = Some(picked);
        match picked {
            Protocol::Dumbpipe => Ok(Dialed::Dumbpipe(Arc::new(Mutex::new(Some(conn))))),
            _ => Ok(Dialed::Kith(kith_proto::wait_for_welcome(conn).await?)),
        }
    }
}

/// Why a connection that was ready has closed.
fn closed_error(reason: ConnectionError) -> ConnectError {
    match &reason {
        ConnectionError::ApplicationClosed(close) if close.error_code == NOT_PAIRED => {
            ConnectError::NotPaired
        }
        _ => ConnectError::Unreachable(reason.into()),
    }
}

fn is_connection_lost(e: &OpenStreamError) -> bool {
    // A failed header write also means the connection went away: the
    // stream is brand new, so nothing else can have reset it.
    matches!(
        e,
        OpenStreamError::Connection(_) | OpenStreamError::Frame(_)
    )
}

/// How `conn` currently reaches the peer, for logs: `direct`, `relay`, or
/// `unknown` (a brand-new connection's path list can lag behind its
/// handshake).
fn selected_path(conn: &Connection) -> &'static str {
    let paths = conn.paths();
    match paths.iter().find(|p| p.is_selected()) {
        Some(p) if p.is_relay() => "relay",
        Some(_) => "direct",
        None => "unknown",
    }
}

/// Closes the endpoint of `generation` once it has had no leases for
/// `idle`. Ends early if the endpoint is replaced or the target dropped.
async fn close_when_idle(target: Weak<Target>, generation: u64, idle: Duration) {
    let mut wait = idle;
    loop {
        tokio::time::sleep(wait).await;
        let Some(target) = target.upgrade() else {
            return;
        };
        let endpoint = {
            let mut state = target.state();
            if !matches!(&state.endpoint, Some((g, _)) if *g == generation) {
                return;
            }
            let idle_for = state.last_used.elapsed();
            if state.active > 0 {
                wait = idle;
                continue;
            }
            if idle_for < idle {
                wait = idle - idle_for;
                continue;
            }
            state.session = None;
            state.endpoint.take().expect("checked above").1
        };
        debug!(remote = %target.id.fmt_short(), "closing idle endpoint");
        endpoint.close().await;
        return;
    }
}

/// Keeps a target's endpoint open while a stream is being opened or used.
struct Lease {
    target: Arc<Target>,
    endpoint: Endpoint,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.target.state();
        state.active -= 1;
        state.last_used = Instant::now();
    }
}

/// A new dumbpipe connection, giving up after `timeout`.
async fn connect_dumbpipe(
    endpoint: &Endpoint,
    addr: EndpointAddr,
    timeout: Duration,
) -> anyhow::Result<Connection> {
    match tokio::time::timeout(timeout, endpoint.connect(addr, DUMBPIPE_ALPN)).await {
        Ok(result) => Ok(result?),
        Err(_) => anyhow::bail!("no answer within {}s", timeout.as_secs_f32()),
    }
}

/// A dumbpipe stream on `conn`, or on a new connection (dialled within
/// `timeout`) if `None`. `started` is when opening began, for the log.
async fn dumbpipe_stream(
    lease: Lease,
    addr: EndpointAddr,
    conn: Option<Connection>,
    started: Instant,
    timeout: Duration,
) -> Result<BoxStream, ConnectError> {
    let id = addr.id;
    // dumbpipe accepts a single stream per connection, so every SOCKS
    // connection gets its own iroh connection.
    let conn = match conn {
        Some(conn) => conn,
        None => connect_dumbpipe(&lease.endpoint, addr, timeout)
            .await
            .map_err(ConnectError::Unreachable)?,
    };
    let (mut send, recv) = conn
        .open_bi()
        .await
        .map_err(|e| ConnectError::Other(e.into()))?;
    send.write_all(&DUMBPIPE_HANDSHAKE)
        .await
        .map_err(|e| ConnectError::Other(e.into()))?;
    debug!(
        remote = %id.fmt_short(),
        connect_ms = started.elapsed().as_millis() as u64,
        path = %selected_path(&conn),
        "dumbpipe stream open"
    );
    Ok(Box::new(IrohStream::new(send, recv, conn, lease)))
}

/// One bidirectional QUIC stream, plus the connection it lives on and the
/// lease that keeps its endpoint open.
struct IrohStream {
    send: Option<SendStream>,
    recv: RecvStream,
    keep: Option<(Connection, Lease)>,
    finished: bool,
}

impl IrohStream {
    fn new(send: SendStream, recv: RecvStream, conn: Connection, lease: Lease) -> Self {
        Self {
            send: Some(send),
            recv,
            keep: Some((conn, lease)),
            finished: false,
        }
    }

    fn send(&mut self) -> &mut SendStream {
        self.send.as_mut().expect("only taken on drop")
    }
}

impl AsyncRead for IrohStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        AsyncRead::poll_read(Pin::new(&mut self.recv), cx, buf)
    }
}

impl AsyncWrite for IrohStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        // Qualified: SendStream has inherent methods of the same names.
        AsyncWrite::poll_write(Pin::new(self.send()), cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(self.send()), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = AsyncWrite::poll_shutdown(Pin::new(self.send()), cx);
        if matches!(result, Poll::Ready(Ok(()))) {
            self.finished = true;
        }
        result
    }
}

impl Drop for IrohStream {
    fn drop(&mut self) {
        let (Some(mut send), Some(keep)) = (self.send.take(), self.keep.take()) else {
            return;
        };
        if !self.finished {
            // Aborted (e.g. the browser reset the connection): tell the peer
            // rather than letting it see a clean end of stream.
            send.reset(0u8.into()).ok();
            return;
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                tokio::time::timeout(LINGER, send.stopped()).await.ok();
                drop(keep);
            });
        }
    }
}
