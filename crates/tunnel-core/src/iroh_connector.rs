//! Carries SOCKS connections to iroh endpoints.
//!
//! Every target is an iroh server used by an app, see [`TargetId`]. An
//! app's own server is reached at `<z-base-32 server id>.alt`, the app's
//! origin; a backend the app's pages talk to at
//! `<backend id>.<app id>.alt`. The hostnames are derived from the keys, so
//! the browser origin (and with it cookies, storage and service workers) is
//! tied to the server's identity. z-base-32 is the encoding pkarr uses; 52
//! characters fits a DNS label.
//!
//! The phone talks to each target from its own iroh endpoint, keyed with
//! [`derive_backend_key`] from one master secret and the (app, server)
//! pair, so servers can't tell they are talking to the same phone, nor a
//! backend which other apps the phone uses it from. What an app's own
//! server exposes, at `<label>-<app id>.alt` ([`kith_proto::exposed`]),
//! goes over that server's connection, with the same identity. Endpoints are created
//! on first use and closed again once they have been idle for a while.
//!
//! Two protocols, see [`Protocol`]: dumbpipe's (open mode, a connection per
//! stream) and Kith's paired mode (one long-lived connection per app, a
//! stream per browser connection).
//!
//! Each target has a [`ConnectionState`], published to
//! [`IrohConnector::subscribe`]:
//!
//! - A failed dial makes the server **unreachable** (or **not paired**), and
//!   new CONNECTs to it fail at once instead of each waiting for the dial
//!   timeout. An unreachable server is dialled again in the background
//!   ([`DEFAULT_REDIAL_BACKOFF`]), at once on [`IrohConnector::network_change`]
//!   and on [`IrohConnector::retry`]; "not paired" is believed for
//!   [`NOT_PAIRED_RECHECK`].
//! - A paired-mode connection is watched: its path (direct or relay) is
//!   published as it changes, and a connection that stops hearing from the
//!   server ([`DEFAULT_SILENCE_TIMEOUT`], or [`ANSWER_TIMEOUT`] after a new
//!   stream) is closed and dialled again, so a crashed or restarted server,
//!   or a path lost to a network change, is noticed in seconds.
//! - A connection that keeps closing soon after it was established
//!   ([`SHORT_LIVED`]) counts as unreachable from the second time in a
//!   row, and is dialled again with the same backoff, so a server that
//!   accepts and then drops the phone isn't redialled in a tight loop.
//! - The direct addresses a connection ends up on are remembered (see
//!   [`addr_book`](crate::addr_book)) and used as hints on the next dial.
//!
//! Each new paired-mode connection to a server bumps its
//! [`ServerStatus::generation`]. Whenever a server's published state stops
//! being [`ConnectionState::Connected`], or its generation changes, the
//! connection before has been closed already, so every stream on it has
//! failed by the time anyone hears of the change.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use iroh::endpoint::{
    Builder, ConnectOptions, Connection, ConnectionError, PathId, PathList, RecvStream, SendStream,
    presets,
};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey, TransportAddr};
use kith_proto::close_code::NOT_PAIRED;
use kith_proto::{
    AddLink, ExposedLabel, OpenStreamError, PairClientError, StreamHeader, Welcome,
    derive_backend_key,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Notify, broadcast, watch};
use tokio_stream::StreamExt;
use tracing::{debug, info};

use crate::addr_book::AddrBook;
use crate::connector::{BoxStream, ConnectError, Connector, normalize_host};

/// ALPN of dumbpipe (`dumbpipe::ALPN`).
pub const DUMBPIPE_ALPN: &[u8] = b"DUMBPIPEV0";

/// Sent by the dialling side on every new dumbpipe stream
/// (`dumbpipe::HANDSHAKE`). QUIC only announces a stream to the peer once
/// data is sent on it, and an HTTP client may wait for the server to speak
/// first.
pub const DUMBPIPE_HANDSHAKE: [u8; 5] = *b"hello";

/// How long an endpoint with no open streams is kept before it is closed.
/// An unreachable server is dialled again in the background only for this
/// long after it was last used.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// How long establishing a connection to a server may take. iroh itself
/// keeps trying for about a minute when nobody answers; a server that is up
/// answers in well under a second directly, or a few seconds via a relay
/// (more right after a network change, while the relay connection is set
/// up again).
pub const DEFAULT_DIAL_TIMEOUT: Duration = Duration::from_secs(15);

/// How long dialling a server again after its connection was lost may take
/// before it counts as unreachable, while the dial goes on (up to the dial
/// timeout) and its CONNECTs fail at once. The endpoint is warm then (its
/// relay connected, the server's addresses known), so a server that is up,
/// or just restarted, answers well within it; a cold first dial keeps the
/// whole dial timeout.
pub const DEFAULT_LOST_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a paired-mode connection may go without hearing anything on its
/// selected path before it counts as dead, and is closed and dialled again.
///
/// iroh sends keep-alives on every path every 5 s (fixed), and so does the
/// server, so a working path hears something at least every 5 s plus a
/// round trip even when idle. iroh's own limits are 15 s for a direct path
/// and 30 s for the connection and relay paths, which kept a crashed server
/// looking alive for that long, and streams on a direct path lost to a
/// network change stuck until it was abandoned. The cost: a stream survives
/// a gap of at most this long (a WebSocket reconnects after a longer one).
pub const DEFAULT_SILENCE_TIMEOUT: Duration = Duration::from_secs(8);

/// How long the server has to acknowledge a new stream (at least; three
/// round trips if that is longer) before the connection counts as dead.
/// The stream header is acknowledged within a round trip plus the server's
/// ack delay (25 ms), so silence after it is quicker evidence than waiting
/// for keep-alives.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(3);

/// First and longest wait between background dials of an unreachable
/// server; the wait doubles after each failure.
pub const DEFAULT_REDIAL_BACKOFF: (Duration, Duration) =
    (Duration::from_secs(2), Duration::from_secs(30));

/// A paired-mode connection that ends sooner than this after it was
/// established is short-lived. The first one is dialled again at once (a
/// server restart looks like this); from the second in a row the server
/// counts as unreachable and is dialled again with backoff
/// ([`DEFAULT_REDIAL_BACKOFF`], longer the more there were).
pub const SHORT_LIVED: Duration = Duration::from_secs(10);

/// How long a server's "not paired" is believed: new CONNECTs fail at once
/// meanwhile. Pairing again ([`IrohConnector::add_link`]) or
/// [`IrohConnector::retry`] ends it early.
pub const NOT_PAIRED_RECHECK: Duration = Duration::from_secs(3 * 60);

/// How often a connection's watcher checks that it still hears the server.
const LIVENESS_TICK: Duration = Duration::from_secs(1);

/// How long a finished stream keeps its connection open so the peer can
/// acknowledge the last bytes. Dropping the last handle closes the
/// connection immediately, which could otherwise lose data still in flight.
const LINGER: Duration = Duration::from_secs(5);

const TLD: &str = ".alt";

/// The hostname for an app's own server: `<z-base-32 id>.alt`.
pub fn host_for(id: EndpointId) -> String {
    format!("{}{TLD}", id.to_z32())
}

/// Parses a hostname produced by [`host_for`]. Backend hostnames give
/// `None`; see [`TargetId::from_host`].
pub fn id_from_host(host: &str) -> Option<EndpointId> {
    let host = normalize_host(host);
    let label = host.strip_suffix(TLD)?;
    EndpointId::from_z32(label).ok()
}

/// A server, and the app on whose behalf the phone talks to it. Each one is
/// a separate target: its own hostname, phone identity
/// ([`derive_backend_key`]) and connection.
///
/// - The app's own server (`app == server`): `<server>.alt`, the app's
///   origin. The phone's key is [`derive_client_key`](kith_proto::derive_client_key)'s.
/// - A backend of the app: `<server>.<app>.alt`. Same site as the app's
///   origin (`.alt` is a public suffix), another origin. Streams carry the
///   app's id in [`StreamHeader::from`].
///
/// Displayed in short form, for logs: `<server>` or `<server>@<app>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TargetId {
    pub app: EndpointId,
    pub server: EndpointId,
}

impl TargetId {
    /// An app's own server.
    pub fn own(server: EndpointId) -> Self {
        Self {
            app: server,
            server,
        }
    }

    /// `server` as a backend of `app`. With `app == server`, the same as
    /// [`own`](Self::own).
    pub fn backend(app: EndpointId, server: EndpointId) -> Self {
        Self { app, server }
    }

    /// Whether the server is the app's own.
    pub fn is_own(&self) -> bool {
        self.app == self.server
    }

    /// `<server>.alt` or `<server>.<app>.alt`.
    pub fn host(&self) -> String {
        if self.is_own() {
            host_for(self.server)
        } else {
            format!("{}.{}{TLD}", self.server.to_z32(), self.app.to_z32())
        }
    }

    /// Parses a hostname produced by [`host`](Self::host). `<id>.<id>.alt`
    /// (the same id twice) isn't one: an app's own server has only
    /// `<id>.alt`.
    pub fn from_host(host: &str) -> Option<Self> {
        let host = normalize_host(host);
        let labels = host.strip_suffix(TLD)?;
        match labels.split_once('.') {
            None => Some(Self::own(EndpointId::from_z32(labels).ok()?)),
            Some((server, app)) => {
                let id = Self {
                    app: EndpointId::from_z32(app).ok()?,
                    server: EndpointId::from_z32(server).ok()?,
                };
                (!id.is_own()).then_some(id)
            }
        }
    }

    /// The phone's key towards the server.
    fn key(&self, master: &[u8; 32]) -> SecretKey {
        derive_backend_key(master, self.app, self.server)
    }

    /// What starts every paired-mode stream to the server's app or backend
    /// (not to what it exposes).
    fn header(&self) -> StreamHeader {
        StreamHeader {
            from: (!self.is_own()).then_some(self.app),
            exposed: None,
        }
    }
}

impl From<EndpointId> for TargetId {
    /// The app's own server.
    fn from(server: EndpointId) -> Self {
        Self::own(server)
    }
}

impl fmt::Display for TargetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.server.fmt_short())?;
        if !self.is_own() {
            write!(f, "@{}", self.app.fmt_short())?;
        }
        Ok(())
    }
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

impl From<ConnectionState> for Probe {
    fn from(state: ConnectionState) -> Self {
        match state {
            ConnectionState::Connected { .. } => Self::Reachable,
            ConnectionState::NotPaired { .. } => Self::NotPaired,
            ConnectionState::Unreachable { error, .. } => Self::Unreachable(error),
            // Not after a finished dial; only if the target went away.
            ConnectionState::Idle | ConnectionState::Connecting => {
                Self::Unreachable("no answer".into())
            }
        }
    }
}

/// How a connection reaches its server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    /// Straight to one of the server's IP addresses.
    Direct,
    /// Through a relay server.
    Relay,
}

/// What this phone knows about its connection to one server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    /// No connection and nothing failing: not used yet, or closed after
    /// being idle.
    Idle,
    /// Dialling, or dialling again after the connection was lost (closed by
    /// the server, or gone silent). CONNECTs wait for the attempt.
    Connecting,
    /// Connected. `path` is how the selected path reaches the server, `rtt`
    /// its current round-trip estimate.
    Connected { path: PathKind, rtt: Duration },
    /// The last dial failed (no answer within the dial timeout, or no path
    /// at all). New CONNECTs fail at once while the server is dialled again
    /// in the background; `since` is when it first failed.
    Unreachable { since: SystemTime, error: String },
    /// The server answered but refused this phone: never paired, or
    /// removed. New CONNECTs fail at once for [`NOT_PAIRED_RECHECK`].
    NotPaired { since: SystemTime },
}

impl ConnectionState {
    /// Whether `self` and `other` say the same thing, apart from the
    /// round-trip time (which changes all the time).
    pub fn same_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Connected { path: a, .. }, Self::Connected { path: b, .. }) => a == b,
            (a, b) => a == b,
        }
    }
}

impl fmt::Display for ConnectionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Idle => f.write_str("idle"),
            Self::Connecting => f.write_str("connecting"),
            Self::Connected { path, rtt } => {
                let path = match path {
                    PathKind::Direct => "direct",
                    PathKind::Relay => "relay",
                };
                write!(f, "connected ({path}, rtt {} ms)", rtt.as_millis())
            }
            Self::Unreachable { error, .. } => write!(f, "unreachable ({error})"),
            Self::NotPaired { .. } => f.write_str("not paired"),
        }
    }
}

/// A server's [`ConnectionState`] plus what the app list shows when it
/// isn't connected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerStatus {
    pub state: ConnectionState,
    /// When a connection to the server last worked: now while connected,
    /// otherwise when the last one ended (or pairing last succeeded).
    /// `None` if never in this process; persisting it is up to the app.
    pub last_connected: Option<SystemTime>,
    /// How many paired-mode connections to the server have been
    /// established in this process: one more for each new connection, the
    /// same while one connection changes paths (direct or relay). When it
    /// changes, or the state stops being connected, every stream on the
    /// connection before has already failed. Open-mode (dumbpipe) servers
    /// have a connection per stream, and stay at 0.
    pub generation: u64,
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
    lost_timeout: Duration,
    silence_timeout: Duration,
    redial_backoff: (Duration, Duration),
    addrs: AddrBook,
    events: broadcast::Sender<(TargetId, ServerStatus)>,
}

/// Connects registered `*.alt` hosts to their endpoints. Unregistered hosts
/// are refused even if the labels are valid endpoint ids.
pub struct IrohConnector {
    config: Arc<Config>,
    targets: Mutex<HashMap<TargetId, Arc<Target>>>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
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
                lost_timeout: DEFAULT_LOST_TIMEOUT,
                silence_timeout: DEFAULT_SILENCE_TIMEOUT,
                redial_backoff: DEFAULT_REDIAL_BACKOFF,
                addrs: AddrBook::default(),
                events: broadcast::channel(256).0,
            }),
            targets: Mutex::default(),
        }
    }

    /// [`new`](Self::new) with n0's defaults (relays, address lookup).
    pub fn with_n0(master: [u8; 32]) -> Self {
        Self::new(master, || Endpoint::builder(presets::N0))
    }

    fn config_mut(&mut self) -> &mut Config {
        Arc::get_mut(&mut self.config).expect("config is only shared once targets exist")
    }

    /// How long a target's endpoint is kept without open streams before it
    /// is closed (and with it the cached connection). Default
    /// [`DEFAULT_IDLE_TIMEOUT`].
    ///
    /// # Panics
    ///
    /// If targets have been added already.
    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        self.config_mut().idle_timeout = timeout;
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
        self.config_mut().dial_timeout = timeout;
        self
    }

    /// How long dialling again after a lost connection may take before the
    /// server counts as unreachable (the dial goes on). Default
    /// [`DEFAULT_LOST_TIMEOUT`]; at or above the dial timeout, the dial
    /// timeout decides.
    ///
    /// # Panics
    ///
    /// If targets have been added already.
    pub fn lost_timeout(mut self, timeout: Duration) -> Self {
        self.config_mut().lost_timeout = timeout;
        self
    }

    /// How long a connection may hear nothing on its selected path before
    /// it is replaced. Default [`DEFAULT_SILENCE_TIMEOUT`]; keep it above
    /// the endpoints' keep-alive interval (5 s unless the builder changes
    /// it), or idle connections count as dead.
    ///
    /// # Panics
    ///
    /// If targets have been added already.
    pub fn silence_timeout(mut self, timeout: Duration) -> Self {
        self.config_mut().silence_timeout = timeout;
        self
    }

    /// First and longest wait between background dials of an unreachable
    /// server. Default [`DEFAULT_REDIAL_BACKOFF`].
    ///
    /// # Panics
    ///
    /// If targets have been added already.
    pub fn redial_backoff(mut self, first: Duration, max: Duration) -> Self {
        self.config_mut().redial_backoff = (first, max.max(first));
        self
    }

    /// Keeps the direct addresses each server was last reached on in
    /// `dir` (created if missing), and uses them as dial hints, so the
    /// first connection after a restart can go direct at once. Without it
    /// they are remembered in memory only. See
    /// [`addr_book`](crate::addr_book).
    ///
    /// # Panics
    ///
    /// If targets have been added already.
    pub fn storage_dir(mut self, dir: impl AsRef<Path>) -> io::Result<Self> {
        self.config_mut().addrs = AddrBook::load(dir.as_ref())?;
        Ok(self)
    }

    /// The phone's identity towards `target`: what that server sees.
    pub fn client_id(&self, target: impl Into<TargetId>) -> EndpointId {
        target.into().key(&self.config.master).public()
    }

    /// Registers an app's own server and returns its hostname. Relay URLs
    /// and direct addresses in `addr` (e.g. from a ticket) are dial hints;
    /// with a bare id the endpoint's address lookup has to find it.
    ///
    /// Adding a target again updates its address and protocol; its endpoint
    /// is kept, and so is a cached connection unless the protocol changes.
    pub fn add(&self, addr: impl Into<EndpointAddr>, protocol: Protocol) -> String {
        let addr = addr.into();
        self.add_target(TargetId::own(addr.id), addr, protocol)
    }

    /// [`add`](Self::add) for a backend of `app`: registers
    /// `<server>.<app>.alt`, with the phone's identity for that pair.
    pub fn add_backend(
        &self,
        app: EndpointId,
        addr: impl Into<EndpointAddr>,
        protocol: Protocol,
    ) -> String {
        let addr = addr.into();
        self.add_target(TargetId::backend(app, addr.id), addr, protocol)
    }

    fn add_target(&self, id: TargetId, addr: EndpointAddr, protocol: Protocol) -> String {
        debug_assert_eq!(id.server, addr.id);
        let mut targets = lock(&self.targets);
        if let Some(target) = targets.get(&id) {
            let mut state = target.state();
            state.addr = addr;
            if state.protocol != protocol {
                let before = state.effective_protocol();
                state.protocol = protocol;
                state.learned = None;
                if state.effective_protocol() != before {
                    target.disconnect(&mut state);
                    if matches!(state.phase, Phase::Connected(_) | Phase::Connecting) {
                        target.set_phase(&mut state, Phase::Idle);
                    }
                }
            }
        } else {
            targets.insert(
                id,
                Target::new(self.config.clone(), id, addr, protocol, true),
            );
        }
        id.host()
    }

    /// Adds an app from its link. With an invite, pairs first (from the
    /// endpoint this phone uses for that server) and registers it as
    /// [`Protocol::Paired`]; without one, registers it as
    /// [`Protocol::Auto`]. Returns the hostname.
    ///
    /// Connecting to pair may take the dial timeout. If pairing fails, or
    /// this future is dropped first, a target that wasn't registered
    /// before stays unregistered, and one that was keeps its protocol.
    /// Pairing ends a "not paired" or "unreachable" state.
    pub async fn add_link(&self, link: &AddLink) -> Result<String, AddLinkError> {
        self.add_target_link(TargetId::own(link.addr().id), link)
            .await
    }

    /// [`add_link`](Self::add_link) for a backend of `app`: pairs (with an
    /// invite) with the phone's identity for that pair, and registers
    /// `<server>.<app>.alt`.
    pub async fn add_backend_link(
        &self,
        app: EndpointId,
        link: &AddLink,
    ) -> Result<String, AddLinkError> {
        self.add_target_link(TargetId::backend(app, link.addr().id), link)
            .await
    }

    async fn add_target_link(&self, id: TargetId, link: &AddLink) -> Result<String, AddLinkError> {
        let addr = link.addr().clone();
        let Some(token) = link.invite else {
            return Ok(self.add_target(id, addr, Protocol::Auto));
        };
        // A new target is registered while pairing, for the endpoint to pair
        // from, and removed again unless pairing succeeds.
        let mut unregister = Unregister {
            connector: self,
            target: None,
        };
        let target = {
            let mut targets = lock(&self.targets);
            targets
                .entry(id)
                .or_insert_with(|| {
                    let target = Target::new(
                        self.config.clone(),
                        id,
                        addr.clone(),
                        Protocol::Paired,
                        true,
                    );
                    unregister.target = Some(target.clone());
                    target
                })
                .clone()
        };
        let lease = target.lease(true).await.map_err(AddLinkError::Endpoint)?;
        let dial_timeout = self.config.dial_timeout;
        kith_proto::pair(&lease.endpoint, addr.clone(), &token, dial_timeout).await?;
        drop(lease);
        unregister.target = None;
        info!(remote = %id, "paired");
        let host = self.add_target(id, addr, Protocol::Paired);
        target.paired();
        Ok(host)
    }

    /// Checks whether a server answers and lets this phone in, without
    /// opening a stream.
    ///
    /// For a registered server this is [`retry`](Self::retry): a live
    /// connection answers at once, otherwise it dials now (ignoring a
    /// cached failure), and a new connection is kept for the streams that
    /// follow. `addr` is only used for a server that isn't registered (e.g.
    /// one about to be added); then a temporary endpoint with this phone's
    /// key for that server dials it (offering both protocols, like
    /// [`Protocol::Auto`]) and is closed again.
    ///
    /// Waits as long as dialling does (the dial timeout).
    pub async fn probe(&self, addr: impl Into<EndpointAddr>) -> Probe {
        let addr = addr.into();
        self.probe_target(TargetId::own(addr.id), addr).await
    }

    /// [`probe`](Self::probe) for a backend of `app`, with the phone's
    /// identity for that pair.
    pub async fn probe_backend(&self, app: EndpointId, addr: impl Into<EndpointAddr>) -> Probe {
        let addr = addr.into();
        self.probe_target(TargetId::backend(app, addr.id), addr)
            .await
    }

    async fn probe_target(&self, id: TargetId, addr: EndpointAddr) -> Probe {
        let registered = lock(&self.targets).get(&id).cloned();
        let (target, _temporary) = match registered {
            Some(target) => (target, None),
            None => {
                let target = Target::new(self.config.clone(), id, addr, Protocol::Auto, false);
                (target.clone(), Some(Temporary(target)))
            }
        };
        let probe = Probe::from(target.retry().await.state);
        debug!(remote = %target.id, ?probe, "probed");
        probe
    }

    /// Dials a registered server now, ignoring a cached failure, and
    /// returns its status once the attempt is over (within the dial
    /// timeout). A live connection is returned as is. Counts as using the
    /// server, so background dials continue. `None` if `id` isn't
    /// registered.
    pub async fn retry(&self, id: impl Into<TargetId>) -> Option<ServerStatus> {
        let target = lock(&self.targets).get(&id.into()).cloned()?;
        Some(target.retry().await)
    }

    /// The current status of a registered server.
    pub fn status(&self, id: impl Into<TargetId>) -> Option<ServerStatus> {
        let target = lock(&self.targets).get(&id.into()).cloned()?;
        let state = target.state();
        Some(target.status_of(&state))
    }

    /// Every change of a registered server's [`ConnectionState`] (round-trip
    /// times alone don't count), in order. A receiver that falls behind
    /// gets [`broadcast::error::RecvError::Lagged`]; read [`status`] for
    /// every host then.
    ///
    /// [`status`]: Self::status
    pub fn subscribe(&self) -> broadcast::Receiver<(TargetId, ServerStatus)> {
        self.config.events.subscribe()
    }

    /// Unregisters a target, closes this phone's endpoint for it and
    /// forgets the server's direct addresses (unless another target uses
    /// the same server).
    pub fn remove(&self, id: impl Into<TargetId>) -> bool {
        let Some(target) = lock(&self.targets).remove(&id.into()) else {
            return false;
        };
        self.removed(target);
        true
    }

    /// [`remove`](Self::remove)s every target of `app`: its own server and
    /// its backends. Returns how many there were.
    pub fn remove_app(&self, app: EndpointId) -> usize {
        let removed: Vec<_> = {
            let mut targets = lock(&self.targets);
            let ids: Vec<_> = targets.keys().filter(|id| id.app == app).copied().collect();
            ids.iter().filter_map(|id| targets.remove(id)).collect()
        };
        let count = removed.len();
        for target in removed {
            self.removed(target);
        }
        count
    }

    /// [`remove`](Self::remove) for `target` only, not for another target
    /// registered under its id since.
    fn remove_target(&self, target: &Arc<Target>) {
        let mut targets = lock(&self.targets);
        if targets
            .get(&target.id)
            .is_some_and(|t| Arc::ptr_eq(t, target))
        {
            let target = targets.remove(&target.id).expect("just checked");
            drop(targets);
            self.removed(target);
        }
    }

    fn removed(&self, target: Arc<Target>) {
        let id = target.id;
        let endpoint = {
            let mut state = target.state();
            target.disconnect(&mut state);
            state.phase = Phase::Idle;
            target.stop_redial(&mut state);
            state.endpoint.take()
        };
        let shared = lock(&self.targets).keys().any(|t| t.server == id.server);
        if !shared {
            self.config.addrs.forget(id.server);
        }
        if let Some((_, endpoint)) = endpoint {
            close_in_background(endpoint);
        }
    }

    pub fn hosts(&self) -> Vec<String> {
        lock(&self.targets).keys().map(TargetId::host).collect()
    }

    /// The protocol used for `id`: as registered, or for
    /// [`Protocol::Auto`] what the server picked, once known.
    pub fn protocol(&self, id: impl Into<TargetId>) -> Option<Protocol> {
        let target = lock(&self.targets).get(&id.into()).cloned()?;
        Some(target.state().effective_protocol())
    }

    /// Tells every open endpoint that the network may have changed, so it
    /// rebinds its sockets and looks for new paths at once (see
    /// [`Endpoint::network_change`]), and dials unreachable servers again
    /// now. iroh can't see network changes itself on Android; the app
    /// forwards the system's callbacks here. Harmless when nothing changed.
    /// Returns how many endpoints were told.
    ///
    /// A connection whose path the change broke is noticed by its watcher
    /// (no answer within [`DEFAULT_SILENCE_TIMEOUT`]) and dialled again.
    pub async fn network_change(&self) -> usize {
        let targets: Vec<Arc<Target>> = lock(&self.targets).values().cloned().collect();
        let mut told = 0;
        for target in targets {
            let (endpoint, redial) = {
                let state = target.state();
                let endpoint = state.endpoint.as_ref().map(|(_, e)| e.clone());
                (endpoint, state.redial.clone())
            };
            if let Some(endpoint) = endpoint {
                endpoint.network_change().await;
                told += 1;
            }
            if let Some(redial) = redial {
                debug!(remote = %target.id, "network changed, dialling again");
                redial.notify_one();
            }
        }
        told
    }

    /// Closes every endpoint, waiting for peers to be told, and stops
    /// dialling unreachable servers in the background. Targets stay
    /// registered; using one again opens a new endpoint.
    pub async fn close(&self) {
        let endpoints: Vec<_> = lock(&self.targets)
            .values()
            .filter_map(|t| {
                let mut state = t.state();
                t.endpoint_closed(&mut state);
                t.stop_redial(&mut state);
                state.endpoint.take()
            })
            .collect();
        for (_, endpoint) in endpoints {
            endpoint.close().await;
        }
    }
}

#[async_trait]
impl Connector for IrohConnector {
    /// `<label>-<app>.alt`, what the app's own server exposes as `label`,
    /// goes over that server's connection; see [`kith_proto::exposed`].
    async fn connect(&self, host: &str, _port: u16) -> Result<BoxStream, ConnectError> {
        let unknown = || ConnectError::UnknownHost(host.to_owned());
        let (id, exposed) = match ExposedLabel::from_host(&normalize_host(host)) {
            Some((app, label)) => (TargetId::own(app), Some(label)),
            None => (TargetId::from_host(host).ok_or_else(unknown)?, None),
        };
        let target = lock(&self.targets).get(&id).cloned().ok_or_else(unknown)?;
        target.open(exposed).await
    }
}

/// A CONNECT to an exposed host of a server that can't have one: an
/// open-mode server, or one from before exposed hosts, which would take
/// the stream for the app's own.
fn exposes_nothing() -> ConnectError {
    ConnectError::Refused(io::Error::other("the server exposes nothing"))
}

/// One registered target, and this phone's endpoint for it.
struct Target {
    id: TargetId,
    key: SecretKey,
    config: Arc<Config>,
    /// False for the temporary targets of [`IrohConnector::probe`]: they
    /// don't publish their state, remember addresses or dial again in the
    /// background.
    registered: bool,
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
    endpoint_generation: u64,
    /// Leases out: streams open or being opened, and dials.
    active: usize,
    /// When the target was last used: a CONNECT (even one that failed
    /// fast), a retry or a stream ending. Background dials don't count.
    last_used: Instant,
    /// The current connection attempt, or the connection it made.
    session: Option<Arc<Session>>,
    phase: Phase,
    /// What was published last, with its generation, to publish changes
    /// only.
    published: Option<(ConnectionState, u64)>,
    last_connected: Option<SystemTime>,
    /// Paired-mode connections established so far: the published
    /// [`ServerStatus::generation`].
    connections: u64,
    /// When the current paired-mode connection was established.
    connected_at: Option<Instant>,
    /// Connections in a row that were [`SHORT_LIVED`].
    short_lived: u32,
    /// Wakes the background dialler while one runs (see [`redial`]); it
    /// stops once this is no longer its own.
    redial: Option<Arc<Notify>>,
}

impl TargetState {
    fn effective_protocol(&self) -> Protocol {
        match self.protocol {
            Protocol::Auto => self.learned.unwrap_or(Protocol::Auto),
            p => p,
        }
    }

    fn endpoint(&self) -> Option<&Endpoint> {
        match &self.endpoint {
            Some((_, endpoint)) if !endpoint.is_closed() => Some(endpoint),
            _ => None,
        }
    }
}

/// Where a target stands; its [`ConnectionState`] is derived from this.
enum Phase {
    Idle,
    Connecting,
    Connected(Link),
    Unreachable {
        since: SystemTime,
        error: DialError,
        /// Whether the background dialler is still at it. Only then do
        /// CONNECTs fail at once: once the target has been unused for the
        /// idle timeout the dialler stops, and the next CONNECT dials.
        checking: bool,
    },
    NotPaired {
        since: SystemTime,
        /// Until when CONNECTs fail at once.
        until: Instant,
    },
}

/// What a connected target is connected by.
enum Link {
    /// The paired-mode connection, for its live path and round-trip time.
    Kith(Connection),
    /// Dumbpipe has a connection per stream, so only how the last one went.
    Dumbpipe(PathKind, Duration),
}

/// One connection attempt and its outcome. Everyone who wants a connection
/// while it is in flight awaits the same attempt, so a page load opening
/// many connections at once dials once. The attempt runs in its own task,
/// so it finishes (and its outcome is recorded) even if nobody waits.
struct Session {
    result: watch::Receiver<Option<Result<Dialed, DialError>>>,
    /// Set when the target counts as unreachable while the attempt goes on
    /// (see [`DEFAULT_LOST_TIMEOUT`]): those waiting for it fail now, as
    /// new CONNECTs do, rather than holding the browser's connections
    /// until the dial timeout.
    gave_up: watch::Sender<Option<DialError>>,
}

impl Session {
    async fn wait(&self) -> Result<Dialed, DialError> {
        let mut result = self.result.clone();
        let mut gave_up = self.gave_up.subscribe();
        tokio::select! {
            // An outcome, once there, wins over giving up.
            biased;
            done = result.wait_for(Option::is_some) => match done {
                Ok(result) => result.clone().expect("waited for it"),
                Err(_) => Err(DialError::Other(Arc::new(anyhow::anyhow!(
                    "connection attempt abandoned"
                )))),
            },
            Ok(e) = gave_up.wait_for(Option::is_some) => Err(e.clone().expect("waited for it")),
        }
    }

    /// Those waiting for the attempt fail with `e`; it goes on.
    fn give_up(&self, e: DialError) {
        self.gave_up.send_replace(Some(e));
    }

    /// Whether it is still in flight, or made a connection that is open.
    fn is_usable(&self) -> bool {
        match &*self.result.borrow() {
            // An attempt whose task is gone without a result never ends.
            None => self.result.has_changed().is_ok(),
            Some(Ok(Dialed::Kith(kith))) => kith.conn.close_reason().is_none(),
            Some(_) => false,
        }
    }

    fn made_kith(&self) -> bool {
        matches!(&*self.result.borrow(), Some(Ok(Dialed::Kith(_))))
    }

    fn live_kith(&self) -> bool {
        matches!(&*self.result.borrow(),
            Some(Ok(Dialed::Kith(kith))) if kith.conn.close_reason().is_none())
    }

    /// Closes the paired-mode connection it made, if any.
    fn close(&self) {
        if let Some(Ok(Dialed::Kith(kith))) = &*self.result.borrow() {
            kith.conn.close(0u8.into(), b"closed");
        }
    }
}

#[derive(Clone)]
enum Dialed {
    /// Ready for streams.
    Kith(KithConn),
    /// [`Protocol::Auto`] found a dumbpipe server, or a [`Protocol::Dumbpipe`]
    /// target was dialled in the background. dumbpipe takes one stream per
    /// connection, so whoever takes this connection first uses it;
    /// everyone else dials their own.
    Dumbpipe(Arc<Mutex<Option<Connection>>>),
}

/// A paired-mode connection and what its watcher needs to know about it.
#[derive(Clone)]
struct KithConn {
    conn: Connection,
    /// The server's [`Welcome::exposes`](kith_proto::Welcome::exposes).
    exposes: bool,
    liveness: Arc<Liveness>,
}

/// [`ConnectError`] is not `Clone`, but a shared attempt's error goes to
/// every waiter.
#[derive(Debug, Clone)]
enum DialError {
    NotPaired,
    Unreachable(Arc<anyhow::Error>),
    Other(Arc<anyhow::Error>),
}

impl fmt::Display for DialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPaired => f.write_str("not paired"),
            Self::Unreachable(e) | Self::Other(e) => write!(f, "{e:#}"),
        }
    }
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
    fn new(
        config: Arc<Config>,
        id: TargetId,
        addr: EndpointAddr,
        protocol: Protocol,
        registered: bool,
    ) -> Arc<Self> {
        debug_assert_eq!(id.server, addr.id);
        Arc::new(Self {
            id,
            key: id.key(&config.master),
            config,
            registered,
            creating: tokio::sync::Mutex::new(()),
            state: Mutex::new(TargetState {
                addr,
                protocol,
                learned: None,
                endpoint: None,
                endpoint_generation: 0,
                active: 0,
                last_used: Instant::now(),
                session: None,
                phase: Phase::Idle,
                published: None,
                last_connected: None,
                connections: 0,
                connected_at: None,
                short_lived: 0,
                redial: None,
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, TargetState> {
        lock(&self.state)
    }

    /// A stream to the server, or with `exposed` to what it exposes by that
    /// label.
    async fn open(
        self: &Arc<Self>,
        exposed: Option<ExposedLabel>,
    ) -> Result<BoxStream, ConnectError> {
        self.fail_fast()?;
        let protocol = self.state().effective_protocol();
        if exposed.is_some() && protocol == Protocol::Dumbpipe {
            return Err(exposes_nothing());
        }
        let lease = self.lease(true).await.map_err(ConnectError::Other)?;
        let result = match protocol {
            Protocol::Dumbpipe => self.dumbpipe_stream(lease, None, Instant::now()).await,
            Protocol::Paired | Protocol::Auto => self.kith_stream(lease, exposed).await,
        };
        if let Err(e) = &result
            && !matches!(e, ConnectError::Refused(_))
        {
            // The server may have changed modes: ask it again next time.
            self.state().learned = None;
        }
        result
    }

    /// Fails a CONNECT at once if the server is known to be unreachable
    /// (while the background dialler checks) or not to let this phone in.
    fn fail_fast(&self) -> Result<(), ConnectError> {
        let mut state = self.state();
        state.last_used = Instant::now();
        match &state.phase {
            Phase::Unreachable {
                error,
                checking: true,
                ..
            } => Err(error.clone().into()),
            Phase::NotPaired { until, .. } if Instant::now() < *until => {
                Err(ConnectError::NotPaired)
            }
            _ => Ok(()),
        }
    }

    /// See [`IrohConnector::retry`].
    async fn retry(self: &Arc<Self>) -> ServerStatus {
        {
            let mut state = self.state();
            state.last_used = Instant::now();
            if state.session.as_ref().is_some_and(|s| s.live_kith()) {
                return self.status_of(&state);
            }
        }
        match self.lease(true).await {
            Ok(lease) => {
                let session = self.session(&lease);
                let result = session.wait().await;
                self.release(&session, &result);
            }
            Err(e) => {
                let mut state = self.state();
                self.failed(&mut state, &DialError::Other(Arc::new(e)));
            }
        }
        let state = self.state();
        self.status_of(&state)
    }

    /// Takes a lease on this target's endpoint, creating the endpoint if
    /// there is none. While any lease is out, the endpoint stays open.
    /// `touch`: whether returning the lease counts as using the target
    /// (background dials don't).
    async fn lease(self: &Arc<Self>, touch: bool) -> anyhow::Result<Lease> {
        if let Some(lease) = self.try_lease(touch) {
            return Ok(lease);
        }
        let _creating = self.creating.lock().await;
        if let Some(lease) = self.try_lease(touch) {
            return Ok(lease);
        }
        let endpoint = (self.config.make_builder)()
            .secret_key(self.key.clone())
            .bind()
            .await?;
        debug!(
            remote = %self.id,
            me = %endpoint.id().fmt_short(),
            "endpoint created"
        );
        let generation = {
            let mut state = self.state();
            state.endpoint_generation += 1;
            state.endpoint = Some((state.endpoint_generation, endpoint.clone()));
            state.session = None;
            state.active += 1;
            state.endpoint_generation
        };
        tokio::spawn(close_when_idle(
            Arc::downgrade(self),
            generation,
            self.config.idle_timeout,
        ));
        Ok(Lease {
            target: self.clone(),
            endpoint,
            touch,
        })
    }

    fn try_lease(self: &Arc<Self>, touch: bool) -> Option<Lease> {
        let mut state = self.state();
        let endpoint = state.endpoint()?.clone();
        Some(self.lease_locked(&mut state, endpoint, touch))
    }

    /// A lease on `endpoint`, for a caller already holding the state lock.
    fn lease_locked(
        self: &Arc<Self>,
        state: &mut TargetState,
        endpoint: Endpoint,
        touch: bool,
    ) -> Lease {
        state.active += 1;
        Lease {
            target: self.clone(),
            endpoint,
            touch,
        }
    }

    /// A stream on the cached paired-mode connection, for `exposed` if set.
    /// A connection that turns out to be closed is replaced once,
    /// transparently.
    async fn kith_stream(
        self: &Arc<Self>,
        lease: Lease,
        exposed: Option<ExposedLabel>,
    ) -> Result<BoxStream, ConnectError> {
        let started = Instant::now();
        let mut retried = false;
        let header = StreamHeader {
            exposed,
            ..self.id.header()
        };
        loop {
            let session = self.session(&lease);
            let kith = match session.wait().await {
                Ok(Dialed::Kith(kith)) if header.exposed.is_some() && !kith.exposes => {
                    return Err(exposes_nothing());
                }
                Ok(Dialed::Kith(kith)) => kith,
                Ok(dumbpipe @ Dialed::Dumbpipe(_)) if header.exposed.is_some() => {
                    self.release(&session, &Ok(dumbpipe));
                    return Err(exposes_nothing());
                }
                Ok(Dialed::Dumbpipe(conn)) => {
                    self.forget(&session);
                    let conn = lock(&conn).take();
                    // `started` covers the dial that found dumbpipe.
                    return self.dumbpipe_stream(lease, conn, started).await;
                }
                Err(e) => return Err(e.into()),
            };
            // Before the header goes out, so its acknowledgement counts.
            let heard = heard_on_selected(&kith.conn);
            match kith_proto::open_stream(&kith.conn, &header).await {
                Ok((send, recv)) => {
                    kith.liveness.expect_answer(heard);
                    debug!(
                        remote = %self.id,
                        exposed = header.exposed.as_ref().map(ExposedLabel::as_str),
                        connect_ms = started.elapsed().as_millis() as u64,
                        path = %path_label(&kith.conn),
                        "kith stream open"
                    );
                    return Ok(Box::new(IrohStream::new(send, recv, kith.conn, lease)));
                }
                Err(e) if !retried && is_connection_lost(&e) => {
                    debug!(remote = %self.id, "connection lost ({e}), reconnecting");
                    retried = true;
                }
                Err(e) => {
                    return Err(match kith.conn.close_reason() {
                        Some(reason) => closed_error(reason),
                        None => ConnectError::Other(e.into()),
                    });
                }
            }
        }
    }

    /// The current connection attempt or open connection, or a new attempt
    /// if there is none or the last one failed or has since closed.
    fn session(self: &Arc<Self>, lease: &Lease) -> Arc<Session> {
        let mut state = self.state();
        match &state.session {
            Some(session) if session.is_usable() => session.clone(),
            _ => self.start_dial(&mut state, lease.endpoint.clone(), false),
        }
    }

    /// Starts a connection attempt from `endpoint` in its own task and
    /// makes it the current session. `lost`: the last connection was just
    /// lost, so the target counts as unreachable after the lost timeout.
    fn start_dial(
        self: &Arc<Self>,
        state: &mut TargetState,
        endpoint: Endpoint,
        lost: bool,
    ) -> Arc<Session> {
        let (done, result) = watch::channel(None);
        let session = Arc::new(Session {
            result,
            gave_up: watch::Sender::new(None),
        });
        if let Some(old) = state.session.replace(session.clone())
            && old.made_kith()
        {
            // Replaced after its connection worked: until about now.
            state.last_connected = Some(SystemTime::now());
        }
        // Dialling again after a failure keeps the failure on show (and
        // CONNECTs failing fast) until it succeeds.
        if !matches!(
            state.phase,
            Phase::Unreachable { .. } | Phase::NotPaired { .. }
        ) {
            self.set_phase(state, Phase::Connecting);
        }
        let lease = self.lease_locked(state, endpoint, false);
        // Remembered direct addresses go next to the link's relay URL: the
        // first packet goes to all of them, and the first answer wins.
        let remembered = self.config.addrs.get(self.id.server);
        let addr = state
            .addr
            .clone()
            .with_addrs(remembered.into_iter().map(TransportAddr::Ip));
        let protocol = state.effective_protocol();
        debug!(remote = %self.id, hints = addr.addrs.len(), "dialling");
        let (target, attempt) = (self.clone(), session.clone());
        if lost && self.config.lost_timeout < self.config.dial_timeout {
            tokio::spawn(unreachable_after(
                Arc::downgrade(self),
                Arc::downgrade(&session),
                self.config.lost_timeout,
            ));
        }
        tokio::spawn(async move {
            let result = target.dial(&lease.endpoint, addr, protocol).await;
            // Recorded before waiters wake, so they see the new state.
            target.finish_dial(&attempt, &result);
            done.send_replace(Some(result));
            drop(lease);
        });
        session
    }

    /// Records how the attempt of `session` went, unless it is no longer
    /// the current one (the target was closed or removed meanwhile).
    fn finish_dial(self: &Arc<Self>, session: &Arc<Session>, result: &Result<Dialed, DialError>) {
        let mut state = self.state();
        if !state
            .session
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(s, session))
        {
            return;
        }
        match result {
            Ok(Dialed::Kith(kith)) => {
                state.last_connected = Some(SystemTime::now());
                state.connections += 1;
                state.connected_at = Some(Instant::now());
                self.set_phase(&mut state, Phase::Connected(Link::Kith(kith.conn.clone())));
                tokio::spawn(watch_connection(
                    Arc::downgrade(self),
                    session.clone(),
                    kith.clone(),
                    self.config.silence_timeout,
                ));
            }
            Ok(Dialed::Dumbpipe(conn)) => {
                if let Some(conn) = &*lock(conn) {
                    self.dumbpipe_connected(&mut state, conn);
                }
            }
            Err(e) => self.failed(&mut state, e),
        }
    }

    fn dumbpipe_connected(&self, state: &mut TargetState, conn: &Connection) {
        let (path, rtt) = path_of(conn).unwrap_or((PathKind::Relay, Duration::ZERO));
        state.last_connected = Some(SystemTime::now());
        self.set_phase(state, Phase::Connected(Link::Dumbpipe(path, rtt)));
    }

    /// A dial failed: the target is unreachable (and dialled again in the
    /// background) or not paired.
    fn failed(self: &Arc<Self>, state: &mut TargetState, e: &DialError) {
        let now = SystemTime::now();
        match e {
            DialError::NotPaired => {
                let since = match state.phase {
                    Phase::NotPaired { since, .. } => since,
                    _ => now,
                };
                let until = Instant::now() + NOT_PAIRED_RECHECK;
                self.set_phase(state, Phase::NotPaired { since, until });
            }
            e => {
                let since = match state.phase {
                    Phase::Unreachable { since, .. } => since,
                    _ => now,
                };
                let checking = self.registered;
                self.set_phase(
                    state,
                    Phase::Unreachable {
                        since,
                        error: e.clone(),
                        checking,
                    },
                );
                if checking && state.redial.is_none() {
                    let wake = Arc::new(Notify::new());
                    state.redial = Some(wake.clone());
                    tokio::spawn(redial(Arc::downgrade(self), wake, state.short_lived));
                }
            }
        }
    }

    /// Pairing succeeded: whatever failed before doesn't any more.
    fn paired(&self) {
        let mut state = self.state();
        state.last_connected = Some(SystemTime::now());
        if matches!(
            state.phase,
            Phase::NotPaired { .. } | Phase::Unreachable { .. }
        ) {
            self.set_phase(&mut state, Phase::Idle);
        }
    }

    /// Ends the current connection or connection attempt. A paired-mode
    /// connection is closed first, so its streams have failed before the
    /// new state is published.
    fn disconnect(&self, state: &mut TargetState) {
        if let Some(session) = state.session.take() {
            session.close();
        }
        if let Phase::Connected(Link::Kith(conn)) = &state.phase {
            conn.close(0u8.into(), b"closed");
        }
    }

    /// Stops the background dialler, if one runs.
    fn stop_redial(&self, state: &mut TargetState) {
        if let Some(wake) = state.redial.take() {
            wake.notify_one();
        }
    }

    /// The endpoint is about to be closed by us: nothing is connected any
    /// more, and a failure is no longer being checked.
    fn endpoint_closed(&self, state: &mut TargetState) {
        self.disconnect(state);
        match &mut state.phase {
            Phase::Connected(_) | Phase::Connecting => self.set_phase(state, Phase::Idle),
            Phase::Unreachable { checking, .. } => *checking = false,
            Phase::Idle | Phase::NotPaired { .. } => {}
        }
    }

    /// The watched connection of `session` closed (`reason`), or went
    /// silent and was closed by its watcher. `heard` is when the server
    /// was last heard from.
    fn connection_ended(
        self: &Arc<Self>,
        session: &Arc<Session>,
        reason: Option<ConnectionError>,
        heard: Instant,
    ) {
        let mut state = self.state();
        if !state
            .session
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(s, session))
        {
            // Replaced, or closed with the endpoint.
            return;
        }
        state.session = None;
        state.last_connected = Some(SystemTime::now() - heard.elapsed());
        if let Some(ConnectionError::ApplicationClosed(close)) = &reason
            && close.error_code == NOT_PAIRED
        {
            info!(remote = %self.id, "server removed this phone");
            self.failed(&mut state, &DialError::NotPaired);
            return;
        }
        let lived = state.connected_at.take().map(|at| at.elapsed());
        if lived.is_some_and(|lived| lived < SHORT_LIVED) {
            state.short_lived += 1;
        } else {
            state.short_lived = 0;
        }
        if state.short_lived > 1 {
            // The redial backoff grows with the count (see `redial`).
            let e = anyhow::anyhow!(
                "connection closed within {}s of opening, {} times in a row",
                SHORT_LIVED.as_secs(),
                state.short_lived
            );
            info!(remote = %self.id, "{e}");
            self.failed(&mut state, &DialError::Unreachable(Arc::new(e)));
            return;
        }
        match state.endpoint().cloned() {
            Some(endpoint) => {
                // Closed first, so iroh forgets the old connection's path
                // and the new attempt goes to every address it knows.
                self.start_dial(&mut state, endpoint, true);
            }
            None => self.set_phase(&mut state, Phase::Idle),
        }
    }

    /// The connection of `session` has new paths: publishes the change, and
    /// remembers the server's direct addresses once it is on one.
    fn paths_changed(&self, session: &Arc<Session>, paths: &PathList<'_>) {
        {
            let mut state = self.state();
            if !state
                .session
                .as_ref()
                .is_some_and(|s| Arc::ptr_eq(s, session))
            {
                return;
            }
            self.publish(&mut state);
        }
        let selected_direct = paths.iter().any(|p| p.is_selected() && p.is_ip());
        if !self.registered || !selected_direct {
            return;
        }
        // The selected path first: it is the one that worked best.
        let mut direct: Vec<(bool, SocketAddr)> = paths
            .iter()
            .filter_map(|p| match p.remote_addr() {
                TransportAddr::Ip(addr) => Some((!p.is_selected(), *addr)),
                _ => None,
            })
            .collect();
        direct.sort_by_key(|(unselected, _)| *unselected);
        self.config
            .addrs
            .remember(self.id.server, direct.into_iter().map(|(_, addr)| addr));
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

    /// After waiting for `session` without opening a stream: a dumbpipe
    /// connection has no use (one stream per connection), so it is closed.
    fn release(&self, session: &Arc<Session>, result: &Result<Dialed, DialError>) {
        if let Ok(Dialed::Dumbpipe(conn)) = result {
            self.forget(session);
            if let Some(conn) = lock(conn).take() {
                conn.close(0u8.into(), b"probe");
            }
        }
    }

    fn set_phase(&self, state: &mut TargetState, phase: Phase) {
        state.phase = phase;
        self.publish(state);
    }

    /// Publishes the target's state if it changed since last time.
    fn publish(&self, state: &mut TargetState) {
        if !self.registered {
            return;
        }
        let status = self.status_of(state);
        if state.published.as_ref().is_some_and(|(p, generation)| {
            p.same_as(&status.state) && *generation == status.generation
        }) {
            return;
        }
        info!(
            remote = %self.id,
            state = %status.state,
            generation = status.generation,
            "connection state"
        );
        state.published = Some((status.state.clone(), status.generation));
        self.config.events.send((self.id, status)).ok();
    }

    fn status_of(&self, state: &TargetState) -> ServerStatus {
        let now = SystemTime::now();
        let connection = match &state.phase {
            Phase::Idle => ConnectionState::Idle,
            Phase::Connecting => ConnectionState::Connecting,
            Phase::Connected(Link::Kith(conn)) => {
                // A brand-new connection's path list can lag behind its
                // handshake; the watcher publishes again once it's there.
                let (path, rtt) = path_of(conn).unwrap_or((PathKind::Relay, Duration::ZERO));
                ConnectionState::Connected { path, rtt }
            }
            Phase::Connected(Link::Dumbpipe(path, rtt)) => ConnectionState::Connected {
                path: *path,
                rtt: *rtt,
            },
            Phase::Unreachable { since, error, .. } => ConnectionState::Unreachable {
                since: *since,
                error: error.to_string(),
            },
            Phase::NotPaired { since, .. } => ConnectionState::NotPaired { since: *since },
        };
        let last_connected = match connection {
            ConnectionState::Connected { .. } => Some(now),
            _ => state.last_connected,
        };
        ServerStatus {
            state: connection,
            last_connected,
            generation: state.connections,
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
        let kith = |(conn, welcome): (Connection, Welcome)| KithConn {
            conn,
            exposes: welcome.exposes,
            liveness: Arc::default(),
        };
        match protocol {
            Protocol::Paired => {
                let conn = endpoint
                    .connect(addr, kith_proto::ALPN)
                    .await
                    .map_err(kith_proto::ConnectError::from)?;
                return Ok(Dialed::Kith(kith(
                    kith_proto::wait_for_welcome(conn).await?,
                )));
            }
            Protocol::Dumbpipe => {
                let conn = endpoint
                    .connect(addr, DUMBPIPE_ALPN)
                    .await
                    .map_err(|e| DialError::Unreachable(Arc::new(e.into())))?;
                return Ok(Dialed::Dumbpipe(Arc::new(Mutex::new(Some(conn)))));
            }
            Protocol::Auto => {}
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
        debug!(remote = %self.id, ?picked, "server picked protocol");
        self.state().learned = Some(picked);
        match picked {
            Protocol::Dumbpipe => Ok(Dialed::Dumbpipe(Arc::new(Mutex::new(Some(conn))))),
            _ => Ok(Dialed::Kith(kith(
                kith_proto::wait_for_welcome(conn).await?,
            ))),
        }
    }

    /// A dumbpipe stream on `conn`, or on a new connection (dialled within
    /// the dial timeout) if `None`. `started` is when opening began, for
    /// the log.
    async fn dumbpipe_stream(
        self: &Arc<Self>,
        lease: Lease,
        conn: Option<Connection>,
        started: Instant,
    ) -> Result<BoxStream, ConnectError> {
        // dumbpipe accepts a single stream per connection, so every SOCKS
        // connection gets its own iroh connection.
        let conn = match conn {
            Some(conn) => conn,
            None => {
                let addr = {
                    let state = self.state();
                    let remembered = self.config.addrs.get(self.id.server);
                    state
                        .addr
                        .clone()
                        .with_addrs(remembered.into_iter().map(TransportAddr::Ip))
                };
                let timeout = self.config.dial_timeout;
                match connect_dumbpipe(&lease.endpoint, addr, timeout).await {
                    Ok(conn) => {
                        self.dumbpipe_connected(&mut self.state(), &conn);
                        conn
                    }
                    Err(e) => {
                        let e = DialError::Unreachable(Arc::new(e));
                        self.failed(&mut self.state(), &e);
                        return Err(e.into());
                    }
                }
            }
        };
        let (mut send, recv) = conn
            .open_bi()
            .await
            .map_err(|e| ConnectError::Other(e.into()))?;
        send.write_all(&DUMBPIPE_HANDSHAKE)
            .await
            .map_err(|e| ConnectError::Other(e.into()))?;
        debug!(
            remote = %self.id,
            connect_ms = started.elapsed().as_millis() as u64,
            path = %path_label(&conn),
            "dumbpipe stream open"
        );
        Ok(Box::new(IrohStream::new(send, recv, conn, lease)))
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

/// How `conn` currently reaches the peer, and the round-trip time on that
/// path: the selected path, else a relay path, else any open one (while
/// hole-punching, before one is selected, direct isn't proven yet). `None`
/// while it has none (a brand-new connection's path list can lag behind
/// its handshake).
fn path_of(conn: &Connection) -> Option<(PathKind, Duration)> {
    let paths = conn.paths();
    let path = paths
        .iter()
        .find(|p| p.is_selected())
        .or_else(|| paths.iter().find(|p| p.is_relay()))
        .or_else(|| paths.iter().next())?;
    let kind = if path.is_relay() {
        PathKind::Relay
    } else {
        PathKind::Direct
    };
    Some((kind, path.rtt()))
}

/// [`path_of`] for logs: `direct`, `relay`, or `unknown`.
fn path_label(conn: &Connection) -> &'static str {
    match path_of(conn) {
        Some((PathKind::Direct, _)) => "direct",
        Some((PathKind::Relay, _)) => "relay",
        None => "unknown",
    }
}

/// What a connection has received on its selected path so far: the path,
/// its datagram count and round-trip time. Without a selected path, the
/// whole connection's count. ACKs travel on the path of the packets they
/// acknowledge, so this grows only if that path works.
fn heard_on_selected(conn: &Connection) -> Heard {
    let paths = conn.paths();
    match paths.iter().find(|p| p.is_selected()) {
        Some(p) => {
            let stats = p.stats();
            Heard {
                path: Some(p.id()),
                datagrams: stats.udp_rx.datagrams,
                rtt: stats.rtt,
            }
        }
        None => Heard {
            path: None,
            datagrams: conn.stats().udp_rx.datagrams,
            rtt: Duration::ZERO,
        },
    }
}

#[derive(Debug, Clone, Copy)]
struct Heard {
    path: Option<PathId>,
    datagrams: u64,
    rtt: Duration,
}

/// A stream was opened on a connection and its acknowledgement is due.
#[derive(Default)]
struct Liveness {
    due: Mutex<Option<(Heard, Instant)>>,
    /// Wakes the watcher when an answer becomes due.
    wake: Notify,
}

impl Liveness {
    /// A stream header just went out after `heard`: the server should
    /// answer within [`ANSWER_TIMEOUT`] (or three round trips). One answer
    /// at a time is enough while nothing was heard since the one due was
    /// sent (an answer then counts for both). Otherwise that one was
    /// answered, though the watcher hasn't looked yet, and this one is due.
    fn expect_answer(&self, heard: Heard) {
        let mut due = lock(&self.due);
        let answered = due
            .is_some_and(|(sent, _)| sent.path != heard.path || heard.datagrams > sent.datagrams);
        if due.is_none() || answered {
            let deadline = Instant::now() + ANSWER_TIMEOUT.max(heard.rtt * 3);
            *due = Some((heard, deadline));
            drop(due);
            self.wake.notify_one();
        }
    }

    fn deadline(&self) -> Option<Instant> {
        lock(&self.due).map(|(_, deadline)| deadline)
    }
}

/// How a watched connection ended.
enum End {
    /// Closed, by either side.
    Closed,
    /// Nothing on the selected path for the silence timeout.
    Silent,
    /// No answer to a new stream.
    NoAnswer,
}

/// Watches the paired-mode connection of `session` for as long as it is
/// open: publishes path changes and remembers direct addresses, and closes
/// it once it stops hearing from the server (see
/// [`DEFAULT_SILENCE_TIMEOUT`] and [`ANSWER_TIMEOUT`]). When it ends, the
/// target dials again (or records "not paired").
async fn watch_connection(
    target: Weak<Target>,
    session: Arc<Session>,
    kith: KithConn,
    silence: Duration,
) {
    let conn = &kith.conn;
    let mut paths = conn.paths_stream();
    let mut tick = tokio::time::interval(LIVENESS_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last = heard_on_selected(conn);
    let mut last_at = Instant::now();
    let mut selected: Option<(PathId, bool)> = None;
    let end = loop {
        let deadline = kith.liveness.deadline();
        tokio::select! {
            list = paths.next() => {
                let Some(list) = list else {
                    break End::Closed;
                };
                let now = list.iter().find(|p| p.is_selected()).map(|p| (p.id(), p.is_relay()));
                if now != selected {
                    selected = now;
                    let Some(target) = target.upgrade() else {
                        return;
                    };
                    target.paths_changed(&session, &list);
                }
            }
            _ = conn.closed() => break End::Closed,
            _ = tick.tick() => {}
            // Ticks only notice news; the deadline is checked on time.
            _ = tokio::time::sleep_until((last_at + silence).into()) => {}
            _ = kith.liveness.wake.notified() => {}
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now).into()),
                if deadline.is_some() => {}
        }
        let heard = heard_on_selected(conn);
        let now = Instant::now();
        if heard.path != last.path || heard.datagrams != last.datagrams {
            if heard.path != last.path {
                debug!(remote = %conn.remote_id().fmt_short(), path = ?heard.path, "selected path changed");
            }
            last = heard;
            last_at = now;
        }
        let unanswered = {
            let mut due = lock(&kith.liveness.due);
            match *due {
                // A new path: what was due was sent on the old one, and its
                // retransmission is due on this one. (Dropping it would let
                // a dead server's paths changing hide it until the silence
                // timeout.)
                Some((sent, _)) if sent.path != heard.path => {
                    *due = Some((heard, now + ANSWER_TIMEOUT.max(heard.rtt * 3)));
                    false
                }
                Some((sent, _)) if heard.datagrams > sent.datagrams => {
                    *due = None;
                    false
                }
                Some((_, deadline)) => now >= deadline,
                None => false,
            }
        };
        if unanswered {
            break End::NoAnswer;
        }
        if now.duration_since(last_at) >= silence {
            break End::Silent;
        }
    };
    let Some(target) = target.upgrade() else {
        return;
    };
    let reason = match end {
        End::Closed => conn.close_reason(),
        End::Silent | End::NoAnswer => {
            let why = match end {
                End::Silent => "silent",
                _ => "no answer to a new stream",
            };
            info!(
                remote = %target.id,
                quiet_ms = last_at.elapsed().as_millis() as u64,
                "connection {why}, dialling again"
            );
            // Its streams can't get anywhere either: they fail now rather
            // than when iroh gives up.
            conn.close(0u8.into(), b"no answer");
            None
        }
    };
    if let End::Closed = end {
        debug!(remote = %target.id, ?reason, "connection closed");
    }
    target.connection_ended(&session, reason, last_at);
}

/// The dial of `session`, after a lost connection, has had `after` without
/// an answer: the target counts as unreachable (CONNECTs fail at once)
/// while the dial goes on. Its outcome then decides as usual: connected,
/// or failed, and the background dialler takes over.
async fn unreachable_after(target: Weak<Target>, session: Weak<Session>, after: Duration) {
    tokio::time::sleep(after).await;
    let (Some(target), Some(session)) = (target.upgrade(), session.upgrade()) else {
        return;
    };
    let mut state = target.state();
    let current = state
        .session
        .as_ref()
        .is_some_and(|s| Arc::ptr_eq(s, &session));
    if !current || !matches!(state.phase, Phase::Connecting) {
        return;
    }
    info!(remote = %target.id, "no answer within {}s of losing the connection", after.as_secs_f32());
    let error = DialError::Unreachable(Arc::new(anyhow::anyhow!(
        "no answer within {}s",
        after.as_secs_f32()
    )));
    let checking = target.registered;
    target.set_phase(
        &mut state,
        Phase::Unreachable {
            since: SystemTime::now(),
            error: error.clone(),
            checking,
        },
    );
    drop(state);
    session.give_up(error);
}

/// Dials an unreachable target again in the background: after 2 s, then
/// doubling up to 30 s (the target's [`DEFAULT_REDIAL_BACKOFF`]), and at once
/// when woken (network change). After [`SHORT_LIVED`] connections it starts
/// further up, doubling once for each beyond the second. Stops once the
/// target is no longer unreachable, has been unused for the idle timeout
/// (then the next CONNECT dials itself), or has been closed or removed.
async fn redial(target: Weak<Target>, wake: Arc<Notify>, short_lived: u32) {
    let Some((first, max)) = target.upgrade().map(|t| t.config.redial_backoff) else {
        return;
    };
    let mut backoff = first
        .saturating_mul(1 << short_lived.saturating_sub(2).min(16))
        .min(max);
    let current =
        |state: &TargetState| state.redial.as_ref().is_some_and(|w| Arc::ptr_eq(w, &wake));
    loop {
        let woken = tokio::select! {
            _ = tokio::time::sleep(backoff) => false,
            _ = wake.notified() => true,
        };
        let Some(target) = target.upgrade() else {
            return;
        };
        if woken {
            backoff = first;
        }
        {
            // Decided under the lock that `failed` takes, so a failure
            // never finds a dialler that is about to stop.
            let mut state = target.state();
            if !current(&state) {
                // Closed or removed, or another dialler took over.
                return;
            }
            let unused = state.last_used.elapsed() >= target.config.idle_timeout;
            match &mut state.phase {
                Phase::Unreachable { checking, .. } if unused => {
                    debug!(remote = %target.id, "unused, no longer dialling");
                    *checking = false;
                    state.redial = None;
                    return;
                }
                Phase::Unreachable { checking: true, .. } => {}
                _ => {
                    state.redial = None;
                    return;
                }
            }
        }
        match target.lease(false).await {
            // Closed meanwhile: don't dial from the new endpoint.
            Ok(_) if !current(&target.state()) => return,
            Ok(lease) => {
                let session = target.session(&lease);
                let result = session.wait().await;
                target.release(&session, &result);
            }
            Err(e) => debug!(remote = %target.id, "no endpoint to dial from: {e:#}"),
        }
        backoff = (backoff * 2).min(max);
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
            target.endpoint_closed(&mut state);
            state.endpoint.take().expect("checked above").1
        };
        debug!(remote = %target.id, "closing idle endpoint");
        endpoint.close().await;
        return;
    }
}

/// Keeps a target's endpoint open while a stream is being opened or used,
/// or a dial runs.
struct Lease {
    target: Arc<Target>,
    endpoint: Endpoint,
    /// Whether returning it counts as using the target.
    touch: bool,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.target.state();
        state.active -= 1;
        if self.touch {
            state.last_used = Instant::now();
        }
    }
}

/// Closes `endpoint` on the current runtime, without waiting.
fn close_in_background(endpoint: Endpoint) {
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn(async move { endpoint.close().await });
    }
}

/// Unregisters the target a pairing attempt registered, unless `target`
/// is taken (pairing succeeded): when pairing fails, or its future is
/// dropped (e.g. timed out).
struct Unregister<'a> {
    connector: &'a IrohConnector,
    target: Option<Arc<Target>>,
}

impl Drop for Unregister<'_> {
    fn drop(&mut self) {
        if let Some(target) = self.target.take() {
            self.connector.remove_target(&target);
        }
    }
}

/// The target of a probe of a server that isn't registered: its endpoint
/// is closed once the probe ends, also when it is dropped before (e.g.
/// timed out).
struct Temporary(Arc<Target>);

impl Drop for Temporary {
    fn drop(&mut self) {
        let endpoint = {
            let mut state = self.0.state();
            self.0.disconnect(&mut state);
            state.endpoint.take()
        };
        if let Some((_, endpoint)) = endpoint {
            close_in_background(endpoint);
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_stream_is_due_once_the_last_was_heard_back() {
        let heard = |datagrams| Heard {
            path: None,
            datagrams,
            rtt: Duration::ZERO,
        };
        let due = |liveness: &Liveness| lock(&liveness.due).map(|(sent, _)| sent.datagrams);
        let liveness = Liveness::default();
        liveness.expect_answer(heard(5));
        // Nothing heard in between: an answer counts for both.
        liveness.expect_answer(heard(5));
        assert_eq!(due(&liveness), Some(5));
        // The first was answered, though the watcher hasn't looked yet:
        // the second is due (it was dropped, and a dead server went
        // unnoticed until the silence timeout).
        liveness.expect_answer(heard(12));
        assert_eq!(due(&liveness), Some(12));
    }

    #[test]
    fn target_hosts() {
        let app = SecretKey::from_bytes(&[1; 32]).public();
        let server = SecretKey::from_bytes(&[2; 32]).public();
        let own = TargetId::own(server);
        assert!(own.is_own());
        assert_eq!(own.host(), host_for(server));
        assert_eq!(TargetId::backend(server, server), own);
        assert_eq!(TargetId::from(server), own);
        assert_eq!(own.header(), StreamHeader::default());

        let backend = TargetId::backend(app, server);
        assert!(!backend.is_own());
        assert_eq!(
            backend.host(),
            format!("{}.{}.alt", server.to_z32(), app.to_z32())
        );
        assert_eq!(backend.host().len(), 52 + 1 + 52 + 4);
        assert_eq!(backend.header().from, Some(app));
        assert_eq!(id_from_host(&backend.host()), None);

        for id in [own, backend] {
            assert_eq!(TargetId::from_host(&id.host()), Some(id));
            let loud = format!("{}.", id.host().to_ascii_uppercase());
            assert_eq!(TargetId::from_host(&loud), Some(id));
        }
        for bad in [
            format!("{}.{}.alt", server.to_z32(), server.to_z32()),
            format!("x.{}.{}.alt", server.to_z32(), app.to_z32()),
            format!("{}.{}", server.to_z32(), app.to_z32()),
            format!("notes.{}.alt", app.to_z32()),
            format!("{}..alt", server.to_z32()),
            ".alt".to_owned(),
            "alt".to_owned(),
        ] {
            assert_eq!(TargetId::from_host(&bad), None, "{bad}");
        }
        assert_eq!(own.to_string(), server.fmt_short().to_string());
        assert_eq!(
            backend.to_string(),
            format!("{}@{}", server.fmt_short(), app.fmt_short())
        );
    }
}
