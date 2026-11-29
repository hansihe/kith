//! Android bindings for the browser-side tunnel, generated with uniffi
//! (proc-macro mode, Kotlin through JNA).
//!
//! [`Tunnel`] is the whole proxy in one object: a tokio runtime, an
//! [`IrohConnector`] keyed by the phone's master secret, and a loopback
//! SOCKS5 server with random credentials in front of it. The app hands the
//! [`ProxyConfig`] to the browser extension and adds apps by link.
//!
//! An app's own server is at `<id>.alt`; a server the app's pages use as a
//! backend at `<backend id>.<app id>.alt`, added with
//! [`Tunnel::add_backend`], with the phone's identity for that (app,
//! backend) pair. Every such host has a connection with a [`ServerState`]:
//! read it with
//! [`Tunnel::state`], or get every change through
//! [`Tunnel::set_state_listener`]. [`Tunnel::retry`] dials an app now (for
//! an offline screen's retry), instead of waiting for the background
//! dialler.
//!
//! A signed app (`kith://add?app=<key>&src=<url>`) has no server: its
//! files are fetched, verified and kept on the phone, and the tunnel
//! serves them at `<key>.alt` itself (see `tunnel_core::signed`). It has
//! no [`ServerState`]; [`Tunnel::signed_app`] says which version it has
//! and how the last update check went, [`Tunnel::check_update`] looks for
//! a newer one, [`Tunnel::update_from`] takes another source, and
//! [`Tunnel::set_signed_listener`] hears of changes. Its backends work as
//! an iroh app's. A signed app can also come from a `.kith` bundle file
//! ([`inspect_bundle`], [`Tunnel::add_bundle`]); it then has no source, and
//! its saved link is `kith://add?app=<key>`, which only adds it again
//! while its files are on the phone.
//!
//! On Android, call `KithNative.installContext` (see [`android`]) before
//! creating a [`Tunnel`], so iroh reads the system's DNS servers.

#[cfg(target_os = "android")]
mod android;
mod logging;

use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::runtime::{Handle, Runtime};
use tokio::sync::{Notify, broadcast};
use tokio::task::JoinHandle;
use tracing::{info, warn};
use tunnel_core::iroh::EndpointId;
use tunnel_core::iroh_connector::DEFAULT_DIAL_TIMEOUT;
use tunnel_core::kith_proto::{AddLink, AppLink, Link, LinkParseError, PairClientError, PairError};
use tunnel_core::{
    AddLinkError, AppRouter, Auth, Bundle, BundleAdded, CheckOutcome, FailureKind, IrohConnector,
    PathKind, Probe, ServerStatus, SignedAppError, SignedApps, SocksServer, TargetId, UpdateCheck,
    host_for, id_from_host,
};

pub use logging::init_logging;

uniffi::setup_scaffolding!();

/// How long adding an app (pairing included) may take before it counts as
/// unreachable. A safety net: the dial is bounded by
/// [`DEFAULT_DIAL_TIMEOUT`], the reply by `kith_proto::PAIR_TIMEOUT`.
const ADD_TIMEOUT: Duration = Duration::from_secs(30);

/// How long [`Tunnel::probe`] waits for an answer. A safety net above the
/// dial timeout, which bounds probing already.
const PROBE_TIMEOUT: Duration = DEFAULT_DIAL_TIMEOUT.saturating_add(Duration::from_secs(5));

/// How long [`Tunnel::stop`] waits for peers to be told we're going.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

/// Version of the native library, shown by the app to prove it loaded.
#[uniffi::export]
pub fn version() -> String {
    format!("tunnel-ffi {}", env!("CARGO_PKG_VERSION"))
}

/// What the browser extension needs to use the proxy. The proxy listens on
/// 127.0.0.1 only.
#[derive(Debug, Clone, uniffi::Record)]
pub struct ProxyConfig {
    pub port: u16,
    /// The SOCKS password. The username names the app a request is for,
    /// as its host `<app id>.alt`: the proxy lets it reach that app's own
    /// host and its backends only.
    pub password: String,
    /// The local CA (DER) behind every `.alt` host's certificate: apps are
    /// served over https only, and the browser must trust this CA (and
    /// nothing else should). The same on every start, with storage.
    pub ca_der: Vec<u8>,
}

/// What a link says, for the confirmation screen and the app list.
#[derive(Debug, Clone, uniffi::Record)]
pub struct LinkInfo {
    /// The app's host, `<endpoint id>.alt`: its origin, so the key the app
    /// list uses.
    pub host: String,
    /// The endpoint id (a signed app's publisher key) in z-base-32 (the
    /// host's label), for fingerprints.
    pub endpoint_id: String,
    /// Whether adding pairs first.
    pub has_invite: bool,
    /// The link without its invite, in canonical `kith://add` form: what to
    /// keep for adding the app again. Invites are single-use, so they are
    /// spent once added.
    pub saved_link: String,
    /// A signed app's link (or bundle): no server to probe or pair with.
    pub signed: bool,
    /// For a signed app's link: the base URL its files come from. `None`
    /// for a server's, and for a signed app installed from a bundle.
    pub source: Option<String>,
}

/// Parses a link (anything [`Tunnel::add_link`] accepts) without adding it.
#[uniffi::export]
pub fn inspect_link(link: String) -> Result<LinkInfo, TunnelError> {
    match parse_any_link(&link)? {
        Link::Server(mut link) => {
            let id = link.addr().id;
            let has_invite = link.invite.take().is_some();
            Ok(LinkInfo {
                host: host_for(id),
                endpoint_id: id.to_z32(),
                has_invite,
                saved_link: link.to_string(),
                signed: false,
                source: None,
            })
        }
        Link::App(link) => Ok(app_link_info(&link)),
    }
}

fn app_link_info(link: &AppLink) -> LinkInfo {
    LinkInfo {
        host: host_for(link.publisher),
        endpoint_id: link.publisher.to_z32(),
        has_invite: false,
        saved_link: link.to_string(),
        signed: true,
        source: link.src.as_ref().map(|s| s.to_string()),
    }
}

/// What a `.kith` bundle holds, see [`inspect_bundle`].
#[derive(Debug, Clone, uniffi::Record)]
pub struct BundleInfo {
    /// The app, as its link would say: `saved_link` is
    /// `kith://add?app=<key>`, without a source.
    pub app: LinkInfo,
    pub version: u64,
    /// How many files the manifest lists.
    pub files: u32,
}

/// Opens the `.kith` bundle at `path` and verifies its manifest (its
/// files are checked when it is added, [`Tunnel::add_bundle`]). Blocking:
/// reads the file.
#[uniffi::export]
pub fn inspect_bundle(path: String) -> Result<BundleInfo, TunnelError> {
    let bundle = Bundle::open(std::path::Path::new(&path))?;
    let manifest = bundle.manifest();
    Ok(BundleInfo {
        app: app_link_info(&AppLink::local(manifest.publisher())),
        version: manifest.version(),
        files: manifest.manifest().files.len() as u32,
    })
}

/// A signed app the tunnel has, see [`Tunnel::signed_app`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SignedAppInfo {
    /// The version served.
    pub version: u64,
    /// A newer version, fetched and verified, served from the next page
    /// load on.
    pub staged_version: Option<u64>,
    /// Where updates come from: the source the phone knows, else the one
    /// its manifest declares. `None` for an app from a bundle whose
    /// manifest declares none.
    pub source: Option<String>,
    /// The last update check (kept across restarts).
    pub last_check: Option<LastCheckInfo>,
    /// When a check last worked, or the app was installed (ms since the
    /// Unix epoch).
    pub last_ok_ms: Option<i64>,
}

/// An update check's result, see [`SignedAppInfo::last_check`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LastCheckInfo {
    /// When it finished (ms since the Unix epoch).
    pub at_ms: i64,
    pub result: CheckResult,
    /// A source that failed while another answered (e.g. one a release
    /// names with a typo), for app info.
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum CheckResult {
    UpToDate {
        version: u64,
    },
    Staged {
        version: u64,
    },
    /// `detail` is for logs and app info's details, not a sentence.
    Failed {
        reason: UpdateFailure,
        detail: String,
    },
}

/// Why an update check failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum UpdateFailure {
    /// No answer from the source, or not the file: offline, or the host
    /// is down.
    Unreachable,
    /// The source's release is still uploading (its bundle isn't its
    /// manifest's yet).
    Incomplete,
    /// The source has something that isn't the app: a bad signature, a
    /// file that doesn't match.
    Invalid,
    /// No source to check.
    NoSource,
    Other,
}

/// Implemented by the app to hear about signed apps, see
/// [`Tunnel::set_signed_listener`].
#[uniffi::export(foreign)]
pub trait SignedAppListener: Send + Sync {
    /// `host`'s [`SignedAppInfo`] changed: a check finished, a version was
    /// staged or applied, the app was added. Called in order from one
    /// tunnel thread; return quickly.
    fn on_signed_app(&self, host: String, info: SignedAppInfo);
}

/// What [`Tunnel::check_update`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum UpdateResult {
    /// Nothing newer than `version` (the one served, or one staged).
    UpToDate { version: u64 },
    /// `version` is ready and applies at the next page load.
    Staged { version: u64 },
}

/// What [`Tunnel::add_bundle`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum BundleResult {
    /// The app wasn't on the phone; `version` is installed.
    Installed { version: u64 },
    /// The phone had an older version: `version` is served from the next
    /// page load on.
    Staged { version: u64 },
    /// The phone has `version` already: the bundle's, or a newer one.
    UpToDate { version: u64 },
}

/// Why a server refused an invite.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PairRefusal {
    /// No such invite: never created, revoked, or mistyped.
    UnknownInvite,
    Expired,
    /// Every use of the invite has been redeemed already.
    UsedUp,
    /// The server's app refused this phone.
    Denied,
}

impl From<PairError> for PairRefusal {
    fn from(e: PairError) -> Self {
        match e {
            PairError::Unknown => Self::UnknownInvite,
            PairError::Expired => Self::Expired,
            PairError::UsedUp => Self::UsedUp,
            PairError::Denied => Self::Denied,
        }
    }
}

/// Whether a server answers and lets this phone in, see [`Tunnel::probe`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ProbeResult {
    /// It answered and lets this phone in (or is an open server).
    Reachable,
    /// It answered but doesn't know this phone: pair with a new invite.
    NotPaired,
    /// No usable answer. `reason` is short, for logs and small print.
    Unreachable { reason: String },
}

impl From<Probe> for ProbeResult {
    fn from(p: Probe) -> Self {
        match p {
            Probe::Reachable => Self::Reachable,
            Probe::NotPaired => Self::NotPaired,
            Probe::Unreachable(reason) => Self::Unreachable { reason },
        }
    }
}

/// How a connection reaches its server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ConnectionPath {
    /// Straight to one of the server's addresses (LAN, VPN, IPv6, or
    /// through a hole-punched NAT).
    Direct,
    /// Through a relay server: works everywhere, slower.
    Relay,
}

/// What the phone knows about its connection to one app's server.
///
/// Times are milliseconds since the Unix epoch. The durations below are
/// tunnel-core's defaults (`DEFAULT_IDLE_TIMEOUT`, `DEFAULT_SILENCE_TIMEOUT`,
/// `ANSWER_TIMEOUT`, `DEFAULT_DIAL_TIMEOUT`, `DEFAULT_REDIAL_BACKOFF`,
/// `NOT_PAIRED_RECHECK`); a test checks they still match.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ConnectionState {
    /// No connection and nothing failing: not used yet, or closed after
    /// five idle minutes.
    Idle,
    /// Dialling, with no verdict yet: the first time, or again after the
    /// connection was lost (the server closed it, or it went silent).
    /// Page loads wait for the attempt (at most 15 s).
    Connecting,
    /// Connected. `rtt_ms` is the round-trip time when the state was read
    /// (a change of it alone isn't reported).
    ///
    /// The state lags a server that goes silent (crashed, or the path lost
    /// to a network change): for up to 8 s it still says connected while
    /// the page's streams stall, and only then are they reset and the state
    /// changes. A stream opened meanwhile gives it away sooner, within 3 s.
    Connected { path: ConnectionPath, rtt_ms: u32 },
    /// The last attempt failed (no answer, or a connection that kept
    /// closing right after it opened), and the tunnel keeps dialling in
    /// the background: after 2 s, doubling to 30 s, at once on a network
    /// change, and on [`Tunnel::retry`]. Page loads fail at once ("host
    /// unreachable") meanwhile. It stops after five minutes without use;
    /// the next load dials itself. `since_ms` is when it first failed;
    /// `error` is for logs and small print.
    Unreachable { since_ms: i64, error: String },
    /// The server answered and refuses this phone (never paired, or
    /// removed): retrying won't help until it is paired again with a new
    /// invite. Page loads fail at once ("not allowed") for three minutes,
    /// or until pairing again or [`Tunnel::retry`] asks the server again.
    NotPaired { since_ms: i64 },
}

/// An app's [`ConnectionState`] plus what the app list shows when it isn't
/// connected.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ServerState {
    pub connection: ConnectionState,
    /// When a connection to the server last worked (ms since the Unix
    /// epoch): now while connected, else when the last connection ended or
    /// pairing succeeded. `None` if not in this process: persist it in the
    /// app to show "last seen" across restarts.
    pub last_connected_ms: Option<i64>,
    /// Which connection to the server this is: one more for each new
    /// paired-mode connection in this process (0 before the first), the
    /// same while a connection moves between direct and relay paths. A
    /// state with a new generation is reported even if both say
    /// `Connected` (a connection replaced quickly).
    ///
    /// When the state stops being `Connected`, or the generation changes,
    /// the connection before has been closed already: every stream on it
    /// (a page's fetches, WebSockets) has failed by the time the listener
    /// hears of it, never later. Open-mode (dumbpipe) apps have a
    /// connection per stream and stay at 0.
    pub generation: u64,
}

fn epoch_ms(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i64,
        Err(e) => -(e.duration().as_millis() as i64),
    }
}

impl From<ServerStatus> for ServerState {
    fn from(status: ServerStatus) -> Self {
        use tunnel_core::ConnectionState as S;
        let connection = match status.state {
            S::Idle => ConnectionState::Idle,
            S::Connecting => ConnectionState::Connecting,
            S::Connected { path, rtt } => ConnectionState::Connected {
                path: match path {
                    PathKind::Direct => ConnectionPath::Direct,
                    PathKind::Relay => ConnectionPath::Relay,
                },
                rtt_ms: rtt.as_millis().try_into().unwrap_or(u32::MAX),
            },
            S::Unreachable { since, error } => ConnectionState::Unreachable {
                since_ms: epoch_ms(since),
                error,
            },
            S::NotPaired { since } => ConnectionState::NotPaired {
                since_ms: epoch_ms(since),
            },
        };
        Self {
            connection,
            last_connected_ms: status.last_connected.map(epoch_ms),
            generation: status.generation,
        }
    }
}

/// Implemented by the app to hear about state changes, see
/// [`Tunnel::set_state_listener`].
#[uniffi::export(foreign)]
pub trait StateListener: Send + Sync {
    /// `host`'s state changed. Called in order from one tunnel thread;
    /// return quickly (hand it to the main thread).
    fn on_state(&self, host: String, state: ServerState);
}

/// Errors the UI can act on. `detail` is for logs, not for users.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum TunnelError {
    /// Not a `kith://add` link, ticket, endpoint id or `<id>.alt` host.
    #[error("invalid link: {detail}")]
    InvalidLink { detail: String },
    /// The server answered and refused the invite.
    #[error("pairing refused: {reason:?}")]
    PairingRefused { reason: PairRefusal },
    /// No answer from the server (offline, or no path to it), or for a
    /// signed app, from its source (or a file isn't there).
    #[error("unreachable: {detail}")]
    Unreachable { detail: String },
    /// A signed app's source answered with something that isn't the app
    /// its link names: a manifest by another key or with a bad signature,
    /// or a file that doesn't match its hash. For a bundle: not a bundle,
    /// or one with a file missing or damaged.
    #[error("invalid app: {detail}")]
    InvalidApp { detail: String },
    /// A signed app without a source (installed from a bundle) whose
    /// files aren't on the phone: only opening its bundle again installs
    /// it. Also from checking such an app for updates.
    #[error("no source: {detail}")]
    NoSource { detail: String },
    /// A source given for a signed app has an older version than the phone
    /// (`version` < `have`); the app keeps its source.
    #[error("the source has version {version}, older than this phone's {have}")]
    OlderVersion { version: u64, have: u64 },
    #[error("{detail}")]
    Other { detail: String },
}

impl TunnelError {
    fn other(e: impl std::fmt::Display) -> Self {
        Self::Other {
            detail: e.to_string(),
        }
    }
}

impl From<AddLinkError> for TunnelError {
    fn from(e: AddLinkError) -> Self {
        match e {
            AddLinkError::Pair(PairClientError::Rejected(reason)) => Self::PairingRefused {
                reason: reason.into(),
            },
            AddLinkError::Pair(
                e @ (PairClientError::Unreachable(_)
                | PairClientError::NoAnswer(_)
                | PairClientError::Connection(_)
                | PairClientError::Timeout),
            ) => Self::Unreachable {
                detail: e.to_string(),
            },
            e => Self::other(format!("{e:#}")),
        }
    }
}

impl From<SignedAppError> for TunnelError {
    fn from(e: SignedAppError) -> Self {
        let detail = e.to_string();
        match e {
            SignedAppError::Fetch { .. } | SignedAppError::Incomplete { .. } => {
                Self::Unreachable { detail }
            }
            SignedAppError::Manifest { .. }
            | SignedAppError::Bundle { .. }
            | SignedAppError::Hash { .. }
            | SignedAppError::TooLarge { .. } => Self::InvalidApp { detail },
            SignedAppError::NoSource(_) => Self::NoSource { detail },
            SignedAppError::Older { version, have, .. } => Self::OlderVersion { version, have },
            SignedAppError::NotAdded(_) | SignedAppError::Io(_) => Self::Other { detail },
        }
    }
}

/// The in-app proxy: SOCKS5 on 127.0.0.1 in front of iroh and signed apps.
///
/// Create one per process. Each host is reached from its own iroh endpoint,
/// keyed from the master secret and the app's and server's endpoint ids, so
/// the secret must stay the same across launches or every pairing is lost.
#[derive(uniffi::Object)]
pub struct Tunnel {
    /// `None` once stopped.
    runtime: Mutex<Option<Runtime>>,
    handle: Handle,
    connector: Arc<IrohConnector>,
    signed: Arc<SignedApps>,
    server: Mutex<Option<JoinHandle<()>>>,
    proxy: ProxyConfig,
    listener: Arc<Mutex<Option<Arc<dyn StateListener>>>>,
    signed_listener: Arc<Mutex<Option<Arc<dyn SignedAppListener>>>>,
    /// Makes the forwarder send every app's state to a new listener.
    resync: Arc<Notify>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[uniffi::export]
impl Tunnel {
    /// Starts the runtime and the SOCKS server. `master` is the phone's
    /// 32-byte master secret.
    ///
    /// `storage_dir` is a private directory (e.g. `noBackupFilesDir`) where
    /// the tunnel keeps the direct addresses each server was last reached
    /// on, so the first connection after a restart can skip the relay, and
    /// signed apps' files (in `signed/`), and the local CA that https to
    /// `.alt` hosts ends at. Only used locally; `None` keeps addresses and
    /// the CA in memory and signed apps in a temporary directory.
    #[uniffi::constructor]
    pub fn new(master: Vec<u8>, storage_dir: Option<String>) -> Result<Arc<Self>, TunnelError> {
        logging::init_default();
        let master: [u8; 32] = master.try_into().map_err(|m: Vec<u8>| {
            TunnelError::other(format!("master secret must be 32 bytes, got {}", m.len()))
        })?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("kith-tunnel")
            .enable_all()
            .build()
            .map_err(TunnelError::other)?;
        let handle = runtime.handle().clone();

        let connector = match &storage_dir {
            Some(dir) => IrohConnector::with_n0(master)
                .storage_dir(dir)
                .unwrap_or_else(|e| {
                    warn!(%dir, "can't keep direct addresses there: {e}");
                    IrohConnector::with_n0(master)
                }),
            None => IrohConnector::with_n0(master),
        };
        let connector = Arc::new(connector);
        let signed_dir = match &storage_dir {
            Some(dir) => std::path::Path::new(dir).join("signed"),
            None => std::env::temp_dir().join(format!("kith-signed-{}", std::process::id())),
        };
        let signed = Arc::new(SignedApps::new(&signed_dir).map_err(|e| {
            TunnelError::other(format!("signed apps in {}: {e}", signed_dir.display()))
        })?);
        let router = Arc::new(AppRouter {
            iroh: connector.clone(),
            signed: signed.clone(),
        });
        let password = tunnel_core::Password::random();
        let ca = match &storage_dir {
            Some(dir) => tunnel_core::LocalCa::load_or_create(std::path::Path::new(dir)),
            None => tunnel_core::LocalCa::new(),
        };
        let ca = Arc::new(ca.map_err(|e| TunnelError::other(format!("the local CA: {e:#}")))?);
        let server = runtime
            .block_on(SocksServer::bind(
                "127.0.0.1:0".parse().expect("valid address"),
                Auth::PerApp(password.clone()),
                router,
            ))
            .map_err(|e| TunnelError::other(format!("binding the SOCKS server: {e}")))?
            .with_tls(ca.clone());
        let port = server.local_addr().map_err(TunnelError::other)?.port();
        let server = runtime.spawn(async move {
            if let Err(e) = server.serve().await {
                warn!("SOCKS server stopped: {e}");
            }
        });
        let listener: Arc<Mutex<Option<Arc<dyn StateListener>>>> = Arc::default();
        let resync = Arc::new(Notify::new());
        runtime.spawn(forward_states(
            connector.clone(),
            listener.clone(),
            resync.clone(),
        ));
        let signed_listener: Arc<Mutex<Option<Arc<dyn SignedAppListener>>>> = Arc::default();
        runtime.spawn(forward_signed(signed.clone(), signed_listener.clone()));
        info!(port, "tunnel started");
        Ok(Arc::new(Self {
            runtime: Mutex::new(Some(runtime)),
            handle,
            connector,
            signed,
            server: Mutex::new(Some(server)),
            proxy: ProxyConfig {
                port,
                password: password.0,
                ca_der: ca.der().to_vec(),
            },
            listener,
            signed_listener,
            resync,
        }))
    }

    pub fn proxy_config(&self) -> ProxyConfig {
        self.proxy.clone()
    }

    /// Adds an app from a `kith://add?...` link, a ticket, an endpoint id
    /// or a `<id>.alt` host, and returns its host. With an invite in the
    /// link this pairs first; otherwise the server picks paired or open
    /// mode on the first connection.
    ///
    /// A signed app's link installs it: its manifest and every file are
    /// fetched and verified first (no time limit beyond each request's).
    /// One installed before (in an earlier run) is used as it is, without
    /// going online.
    pub async fn add_link(&self, link: String) -> Result<String, TunnelError> {
        match parse_any_link(&link)? {
            Link::Server(link) => {
                let target = TargetId::own(link.addr().id);
                self.add_target(target, link).await
            }
            Link::App(link) => self.add_signed(link).await,
        }
    }

    /// The signed app at `host`, if it is one the tunnel has.
    pub fn signed_app(&self, host: String) -> Option<SignedAppInfo> {
        signed_info(&self.signed, id_from_host(&host)?)
    }

    /// Sets (or with `None`, clears) the one listener for signed apps'
    /// changes. It gets each change as it happens, not the current
    /// [`signed_app`](Self::signed_app)s.
    pub fn set_signed_listener(&self, listener: Option<Arc<dyn SignedAppListener>>) {
        *lock(&self.signed_listener) = listener;
    }

    /// The escape hatch for a signed app whose source stopped working:
    /// fetches its manifest from `link`'s source (a `kith://add?app=…&src=…`
    /// link with the app's key, or just an https URL) and, if it is the
    /// app's, makes that its source and stages a newer version. Nothing
    /// changes otherwise.
    pub async fn update_from(
        &self,
        host: String,
        link: String,
    ) -> Result<UpdateResult, TunnelError> {
        let id = id_from_host(&host).ok_or_else(|| TunnelError::InvalidLink {
            detail: format!("not an app host: {host:?}"),
        })?;
        let invalid = |detail: String| TunnelError::InvalidLink { detail };
        let link = link.trim();
        let src = if link.starts_with("kith:") {
            let link: AppLink = link
                .parse()
                .map_err(|e: LinkParseError| invalid(e.to_string()))?;
            if link.publisher != id {
                return Err(invalid(format!(
                    "the link is for {}, not {}",
                    link.publisher.fmt_short(),
                    id.fmt_short()
                )));
            }
            link.src
                .ok_or_else(|| invalid("the link has no source".into()))?
        } else {
            AppLink::new(id, link)
                .map_err(|e| invalid(e.to_string()))?
                .src
                .expect("new sets it")
        };
        let signed = self.signed.clone();
        let check = self
            .handle
            .spawn(async move { signed.update_from(id, &src).await })
            .await
            .map_err(|e| TunnelError::other(format!("tunnel stopped ({e})")))??;
        Ok(match check {
            UpdateCheck::UpToDate { version } => UpdateResult::UpToDate { version },
            UpdateCheck::Staged { version } => UpdateResult::Staged { version },
        })
    }

    /// Installs the signed app in the `.kith` bundle at `path` (its
    /// manifest and every file verified), and adds it; see
    /// [`BundleResult`]. One that is on the phone is updated from it if
    /// the bundle is newer, and keeps its source. The file can be deleted
    /// afterwards.
    pub async fn add_bundle(&self, path: String) -> Result<BundleResult, TunnelError> {
        let signed = self.signed.clone();
        let (host, added) = self
            .handle
            .spawn(async move { signed.add_bundle(std::path::Path::new(&path)).await })
            .await
            .map_err(|e| TunnelError::other(format!("tunnel stopped ({e})")))?
            .inspect_err(|e| warn!("adding a bundle failed: {e}"))?;
        info!(%host, ?added, "signed app added from a bundle");
        Ok(match added {
            BundleAdded::Installed { version } => BundleResult::Installed { version },
            BundleAdded::Staged { version } => BundleResult::Staged { version },
            BundleAdded::UpToDate { version } => BundleResult::UpToDate { version },
        })
    }

    /// Fetches the signed app's manifest from its source and, if it has a
    /// higher version, the new files. The new version is served from the
    /// next page load on. (Page loads check by themselves at most hourly.)
    /// `NoSource` for an app installed from a bundle.
    pub async fn check_update(&self, host: String) -> Result<UpdateResult, TunnelError> {
        let id = id_from_host(&host).ok_or_else(|| TunnelError::InvalidLink {
            detail: format!("not an app host: {host:?}"),
        })?;
        let signed = self.signed.clone();
        let check = self
            .handle
            .spawn(async move { signed.check_update(id).await })
            .await
            .map_err(|e| TunnelError::other(format!("tunnel stopped ({e})")))??;
        Ok(match check {
            UpdateCheck::UpToDate { version } => UpdateResult::UpToDate { version },
            UpdateCheck::Staged { version } => UpdateResult::Staged { version },
        })
    }

    /// Adds the server behind `link` (anything [`add_link`] accepts) as a
    /// backend of the app at `app_host` (`<app id>.alt`), and returns the
    /// backend's host, `<backend id>.<app id>.alt`. The phone uses an
    /// identity for this (app, backend) pair only: with an invite it pairs
    /// with that, and a pairing for another app, or for the server as an
    /// app of its own, doesn't count.
    ///
    /// The app doesn't have to be registered (an app served from elsewhere
    /// isn't). A server can't be a backend of itself: that is the app's own
    /// server, added with [`add_link`].
    ///
    /// [`add_link`]: Self::add_link
    pub async fn add_backend(&self, app_host: String, link: String) -> Result<String, TunnelError> {
        let link = parse_link(&link)?;
        let target = backend_target(&app_host, &link)?;
        self.add_target(target, link).await
    }

    /// Checks whether the server behind `link` (anything [`add_link`]
    /// accepts, e.g. a saved app's host) answers and lets this phone in.
    /// Reuses a registered app's endpoint and live connection; an app that
    /// isn't registered is dialled from a temporary endpoint. Any invite in
    /// the link is ignored. Gives up after the dial timeout (15 s). Only
    /// fails for a link that doesn't parse.
    ///
    /// [`add_link`]: Self::add_link
    pub async fn probe(&self, link: String) -> Result<ProbeResult, TunnelError> {
        let link = parse_link(&link)?;
        let target = TargetId::own(link.addr().id);
        self.probe_target(target, link).await
    }

    /// [`probe`](Self::probe) for the server behind `link` as a backend of
    /// the app at `app_host`, with the phone's identity for that pair.
    pub async fn probe_backend(
        &self,
        app_host: String,
        link: String,
    ) -> Result<ProbeResult, TunnelError> {
        let link = parse_link(&link)?;
        let target = backend_target(&app_host, &link)?;
        self.probe_target(target, link).await
    }

    /// The state of a registered host's connection (an app's own server or
    /// a backend); `None` if `host` isn't registered.
    pub fn state(&self, host: String) -> Option<ServerState> {
        let id = TargetId::from_host(&host)?;
        self.connector.status(id).map(ServerState::from)
    }

    /// Sets (or with `None`, clears) the one listener for state changes.
    /// It first gets every registered host's current state, then each
    /// change as it happens (round-trip times alone don't count).
    pub fn set_state_listener(&self, listener: Option<Arc<dyn StateListener>>) {
        let set = listener.is_some();
        *lock(&self.listener) = listener;
        if set {
            self.resync.notify_one();
        }
    }

    /// Dials a registered host now, ignoring a cached failure, and returns
    /// its state once the attempt is over (at most 15 s): `Connected`,
    /// `Unreachable` or `NotPaired`. A live connection returns at once.
    /// For an offline screen's retry button and its automatic retries;
    /// counts as using the app, so background dialling continues.
    pub async fn retry(&self, host: String) -> Result<ServerState, TunnelError> {
        let id = TargetId::from_host(&host).ok_or_else(|| TunnelError::InvalidLink {
            detail: format!("not an app or backend host: {host:?}"),
        })?;
        let connector = self.connector.clone();
        let status = self
            .handle
            .spawn(async move { connector.retry(id).await })
            .await
            .map_err(|e| TunnelError::other(format!("tunnel stopped ({e})")))?
            .ok_or_else(|| TunnelError::other(format!("{host} isn't registered")))?;
        let state = ServerState::from(status);
        info!(remote = %id, state = ?state.connection, "retry");
        Ok(state)
    }

    /// Unregisters a host (an app's own server, a signed app, or one
    /// backend) and closes this phone's endpoint for it, or deletes the
    /// signed app's files. Returns whether it was registered.
    pub fn remove(&self, host: String) -> bool {
        if let Some(app) = id_from_host(&host)
            && self.signed.remove(app)
        {
            return true;
        }
        let Some(id) = TargetId::from_host(&host) else {
            return false;
        };
        // The connector closes the endpoint on the current runtime.
        let _guard = self.handle.enter();
        self.connector.remove(id)
    }

    /// Unregisters every host of the app at `app_host` (`<app id>.alt`):
    /// its own server (or as a signed app, its files) and all its
    /// backends. Returns how many there were.
    pub fn remove_app(&self, app_host: String) -> u32 {
        let Some(app) = id_from_host(&app_host) else {
            return 0;
        };
        let _guard = self.handle.enter();
        let signed = u32::from(self.signed.remove(app));
        signed + self.connector.remove_app(app) as u32
    }

    /// Every registered host (apps' own servers, signed apps and
    /// backends), in no particular order.
    pub fn hosts(&self) -> Vec<String> {
        let mut hosts = self.connector.hosts();
        hosts.extend(self.signed.hosts());
        hosts
    }

    /// Call when the system reports a network change: iroh can't see those
    /// on Android. Returns at once; the endpoints rebind in the background,
    /// and unreachable apps are dialled again now.
    pub fn network_changed(&self) {
        let connector = self.connector.clone();
        self.handle.spawn(async move {
            let told = connector.network_change().await;
            info!(endpoints = told, "network change");
        });
    }

    /// Stops the SOCKS server and closes every endpoint. Idempotent; the
    /// object is unusable afterwards.
    pub fn stop(&self) {
        let Some(runtime) = lock(&self.runtime).take() else {
            return;
        };
        if let Some(server) = lock(&self.server).take() {
            server.abort();
        }
        let connector = self.connector.clone();
        runtime.block_on(async {
            tokio::time::timeout(CLOSE_TIMEOUT, connector.close())
                .await
                .ok();
        });
        runtime.shutdown_timeout(Duration::from_secs(1));
        info!("tunnel stopped");
    }
}

impl Tunnel {
    async fn add_signed(&self, link: AppLink) -> Result<String, TunnelError> {
        let signed = self.signed.clone();
        let id = link.publisher;
        let host = self
            .handle
            .spawn(async move { signed.add(&link).await })
            .await
            .map_err(|e| TunnelError::other(format!("tunnel stopped ({e})")))?
            .inspect_err(|e| warn!(app = %id.fmt_short(), "adding signed app failed: {e}"))?;
        info!(%host, "signed app added");
        Ok(host)
    }

    async fn add_target(&self, target: TargetId, link: AddLink) -> Result<String, TunnelError> {
        let connector = self.connector.clone();
        let host = self
            .handle
            .spawn(async move {
                let add = async {
                    if target.is_own() {
                        connector.add_link(&link).await
                    } else {
                        connector.add_backend_link(target.app, &link).await
                    }
                };
                match tokio::time::timeout(ADD_TIMEOUT, add).await {
                    Ok(result) => result.map_err(TunnelError::from),
                    Err(_) => Err(TunnelError::Unreachable {
                        detail: format!("no answer within {ADD_TIMEOUT:?}"),
                    }),
                }
            })
            .await
            .map_err(|e| TunnelError::other(format!("tunnel stopped ({e})")))?
            .inspect_err(|e| warn!(remote = %target, "adding failed: {e}"))?;
        let me = self.connector.client_id(target);
        info!(%host, me = %me.fmt_short(), "added");
        Ok(host)
    }

    async fn probe_target(
        &self,
        target: TargetId,
        link: AddLink,
    ) -> Result<ProbeResult, TunnelError> {
        let addr = link.addr().clone();
        let connector = self.connector.clone();
        let result = self
            .handle
            .spawn(async move {
                let probe = async {
                    if target.is_own() {
                        connector.probe(addr).await
                    } else {
                        connector.probe_backend(target.app, addr).await
                    }
                };
                match tokio::time::timeout(PROBE_TIMEOUT, probe).await {
                    Ok(probe) => probe.into(),
                    Err(_) => ProbeResult::Unreachable {
                        reason: format!("no answer within {PROBE_TIMEOUT:?}"),
                    },
                }
            })
            .await
            .map_err(|e| TunnelError::other(format!("tunnel stopped ({e})")))?;
        info!(remote = %target, ?result, "probe");
        Ok(result)
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        if let Some(runtime) = lock(&self.runtime).take() {
            // Drop may run on any thread, even a runtime's, where blocking
            // would panic.
            runtime.shutdown_background();
        }
    }
}

/// Sends state changes to the app's listener, in order. After falling
/// behind, or for a new listener, sends every app's current state.
async fn forward_states(
    connector: Arc<IrohConnector>,
    listener: Arc<Mutex<Option<Arc<dyn StateListener>>>>,
    resync: Arc<Notify>,
) {
    let mut events = connector.subscribe();
    loop {
        let changes: Vec<(String, ServerState)> = tokio::select! {
            event = events.recv() => match event {
                Ok((id, status)) => vec![(id.host(), status.into())],
                Err(broadcast::error::RecvError::Lagged(_)) => all_states(&connector),
                Err(broadcast::error::RecvError::Closed) => return,
            },
            _ = resync.notified() => all_states(&connector),
        };
        let Some(listener) = lock(&listener).clone() else {
            continue;
        };
        for (host, state) in changes {
            listener.on_state(host, state);
        }
    }
}

/// Sends signed apps' changes to the app's listener, in order.
async fn forward_signed(
    signed: Arc<SignedApps>,
    listener: Arc<Mutex<Option<Arc<dyn SignedAppListener>>>>,
) {
    let mut events = signed.subscribe();
    loop {
        let ids = match events.recv().await {
            Ok(id) => vec![id],
            // Fell behind: every app.
            Err(broadcast::error::RecvError::Lagged(_)) => signed
                .hosts()
                .iter()
                .filter_map(|h| id_from_host(h))
                .collect(),
            Err(broadcast::error::RecvError::Closed) => return,
        };
        let Some(listener) = lock(&listener).clone() else {
            continue;
        };
        for id in ids {
            if let Some(info) = signed_info(&signed, id) {
                listener.on_signed_app(host_for(id), info);
            }
        }
    }
}

fn signed_info(signed: &SignedApps, id: EndpointId) -> Option<SignedAppInfo> {
    let info = signed.info(id)?;
    Some(SignedAppInfo {
        version: info.version,
        staged_version: info.staged,
        source: info.src.map(|s| s.to_string()),
        last_check: info.last_check.map(|c| LastCheckInfo {
            at_ms: c.at_ms as i64,
            result: match c.outcome {
                CheckOutcome::UpToDate { version } => CheckResult::UpToDate { version },
                CheckOutcome::Staged { version } => CheckResult::Staged { version },
                CheckOutcome::Failed { kind, detail } => CheckResult::Failed {
                    reason: match kind {
                        FailureKind::Unreachable => UpdateFailure::Unreachable,
                        FailureKind::Incomplete => UpdateFailure::Incomplete,
                        FailureKind::Invalid => UpdateFailure::Invalid,
                        FailureKind::NoSource => UpdateFailure::NoSource,
                        FailureKind::Other => UpdateFailure::Other,
                    },
                    detail,
                },
            },
            warning: c.warning,
        }),
        last_ok_ms: info.last_ok_ms.map(|t| t as i64),
    })
}

fn all_states(connector: &IrohConnector) -> Vec<(String, ServerState)> {
    connector
        .hosts()
        .into_iter()
        .filter_map(|host| {
            let status = connector.status(TargetId::from_host(&host)?)?;
            Some((host, status.into()))
        })
        .collect()
}

/// `link`'s server as a backend of the app at `app_host`.
fn backend_target(app_host: &str, link: &AddLink) -> Result<TargetId, TunnelError> {
    let app = id_from_host(app_host).ok_or_else(|| TunnelError::InvalidLink {
        detail: format!("not an app host: {app_host:?}"),
    })?;
    let server = link.addr().id;
    if server == app {
        return Err(TunnelError::InvalidLink {
            detail: "a server can't be a backend of its own app".into(),
        });
    }
    Ok(TargetId::backend(app, server))
}

/// [`parse_link`], or a signed app's link.
fn parse_any_link(s: &str) -> Result<Link, TunnelError> {
    match s.trim().parse::<AppLink>() {
        Ok(link) => return Ok(Link::App(link)),
        // Its own errors only for what is a signed app's link.
        Err(e @ (LinkParseError::AppKey(_) | LinkParseError::Source(_))) if s.contains("app=") => {
            return Err(TunnelError::InvalidLink {
                detail: e.to_string(),
            });
        }
        Err(_) => {}
    }
    parse_link(s).map(Link::Server)
}

/// Parses what a user might paste or scan: a link or a bare ticket (both
/// [`AddLink`]), an endpoint id or a `<id>.alt` host.
fn parse_link(s: &str) -> Result<AddLink, TunnelError> {
    let s = s.trim();
    let link_err = match AddLink::from_str(s) {
        Ok(link) => return Ok(link),
        Err(e) => e,
    };
    let id = id_from_host(s).or_else(|| EndpointId::from_str(s).ok());
    id.map(|id| AddLink::new(id, None))
        .ok_or_else(|| TunnelError::InvalidLink {
            detail: link_err.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use tunnel_core::iroh::{EndpointAddr, SecretKey};
    use tunnel_core::iroh_tickets::endpoint::EndpointTicket;
    use tunnel_core::kith_proto::InviteToken;

    use super::*;

    #[test]
    fn parses_links_tickets_ids_and_hosts() {
        let id = SecretKey::generate().public();
        let invite = InviteToken::generate();
        let link = AddLink::new(id, Some(invite));
        assert_eq!(parse_link(&link.to_string()).unwrap().invite, Some(invite));

        let ticket = EndpointTicket::new(EndpointAddr::new(id)).to_string();
        for s in [
            ticket,
            id.to_string(),
            host_for(id),
            format!("  {}\n", host_for(id)),
        ] {
            let parsed = parse_link(&s).unwrap();
            assert_eq!(parsed.addr().id, id, "{s}");
            assert_eq!(parsed.invite, None);
        }

        for bad in [
            "",
            "kith://add",
            "kith://nope?ticket=x",
            "myapp.alt",
            "hello",
        ] {
            assert!(
                matches!(parse_link(bad), Err(TunnelError::InvalidLink { .. })),
                "{bad}"
            );
        }
    }

    #[test]
    fn inspects_links_without_keeping_invites() {
        let id = SecretKey::generate().public();
        let with_invite = AddLink::new(id, Some(InviteToken::generate()));
        let info = inspect_link(with_invite.to_string()).unwrap();
        assert_eq!(info.host, host_for(id));
        assert_eq!(info.endpoint_id, id.to_z32());
        assert!(info.has_invite);
        assert_eq!(info.saved_link, AddLink::new(id, None).to_string());

        // Bare tickets and hosts come back as links too.
        let ticket = EndpointTicket::new(EndpointAddr::new(id)).to_string();
        for s in [ticket, host_for(id)] {
            let info = inspect_link(s).unwrap();
            assert!(!info.has_invite);
            assert_eq!(info.saved_link, AddLink::new(id, None).to_string());
            let again = inspect_link(info.saved_link).unwrap();
            assert_eq!(again.host, host_for(id));
        }

        assert!(matches!(
            inspect_link("nope".into()),
            Err(TunnelError::InvalidLink { .. })
        ));
    }

    #[test]
    fn inspects_signed_app_links() {
        let key = SecretKey::generate().public();
        let link = format!(
            "kith://add?app={}&src=https://example.com/notes",
            key.to_z32()
        );
        let info = inspect_link(link).unwrap();
        assert_eq!(info.host, host_for(key));
        assert_eq!(info.endpoint_id, key.to_z32());
        assert!(!info.has_invite);
        assert_eq!(info.source.as_deref(), Some("https://example.com/notes/"));
        assert_eq!(
            info.saved_link,
            AppLink::new(key, "https://example.com/notes/")
                .unwrap()
                .to_string()
        );
        assert!(info.signed);
        assert!(inspect_link(info.saved_link).is_ok());

        // Without a source: an app installed from a bundle.
        let local = inspect_link(format!("kith://add?app={}", key.to_z32())).unwrap();
        assert!(local.signed && local.source.is_none());
        assert_eq!(local.host, host_for(key));

        for bad in [
            format!("kith://add?app={}&src=http://example.com/", key.to_z32()),
            "kith://add?app=nope&src=https://example.com/".into(),
        ] {
            assert!(
                matches!(
                    inspect_link(bad.clone()),
                    Err(TunnelError::InvalidLink { .. })
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn tunnel_lifecycle() {
        assert!(Tunnel::new(vec![0; 31], None).is_err());

        let dir = std::env::temp_dir().join(format!("tunnel-ffi-{}", rand_suffix()));
        let tunnel = Tunnel::new(
            SecretKey::generate().to_bytes().to_vec(),
            Some(dir.to_string_lossy().into_owned()),
        )
        .unwrap();
        let config = tunnel.proxy_config();
        assert_ne!(config.port, 0);
        assert!(!config.password.is_empty());
        std::net::TcpStream::connect(("127.0.0.1", config.port)).unwrap();

        // A bare id registers without dialling.
        let id = SecretKey::generate().public();
        let host = tunnel
            .handle
            .block_on(tunnel.add_link(id.to_string()))
            .unwrap();
        assert_eq!(host, host_for(id));
        assert_eq!(tunnel.hosts(), vec![host.clone()]);
        assert_eq!(
            tunnel.state(host.clone()).unwrap().connection,
            ConnectionState::Idle
        );
        assert!(
            tunnel
                .state(host_for(SecretKey::generate().public()))
                .is_none()
        );

        // A new listener hears every app's state first.
        let (tx, rx) = std::sync::mpsc::channel();
        tunnel.set_state_listener(Some(Arc::new(Recorder(Mutex::new(tx)))));
        let (heard, state) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(heard, host);
        assert_eq!(state.connection, ConnectionState::Idle);

        // Dialling is tested in tunnel-core (without internet).
        assert!(matches!(
            tunnel.handle.block_on(tunnel.retry("nope".into())),
            Err(TunnelError::InvalidLink { .. })
        ));
        let unknown = host_for(SecretKey::generate().public());
        assert!(matches!(
            tunnel.handle.block_on(tunnel.retry(unknown)),
            Err(TunnelError::Other { .. })
        ));
        tunnel.set_state_listener(None);
        tunnel.network_changed();
        assert!(matches!(
            tunnel.handle.block_on(tunnel.probe("nope".into())),
            Err(TunnelError::InvalidLink { .. })
        ));
        assert!(tunnel.remove(host.clone()));
        assert!(!tunnel.remove(host));
        assert!(tunnel.hosts().is_empty());

        // Backends: registered under the app's host, without dialling.
        let (app, backend) = (
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        );
        let app_host = host_for(app);
        let backend_host = tunnel
            .handle
            .block_on(tunnel.add_backend(app_host.clone(), backend.to_string()))
            .unwrap();
        assert_eq!(backend_host, TargetId::backend(app, backend).host());
        assert_eq!(tunnel.hosts(), vec![backend_host.clone()]);
        assert_eq!(
            tunnel.state(backend_host.clone()).unwrap().connection,
            ConnectionState::Idle
        );
        for (app_host, link) in [
            (app_host.clone(), app.to_string()),
            (backend_host.clone(), backend.to_string()),
            ("nope".into(), backend.to_string()),
        ] {
            assert!(
                matches!(
                    tunnel
                        .handle
                        .block_on(tunnel.add_backend(app_host.clone(), link)),
                    Err(TunnelError::InvalidLink { .. })
                ),
                "{app_host}"
            );
        }
        tunnel
            .handle
            .block_on(tunnel.add_link(app.to_string()))
            .unwrap();
        assert_eq!(tunnel.hosts().len(), 2);
        assert_eq!(tunnel.remove_app(app_host.clone()), 2);
        assert!(tunnel.hosts().is_empty());
        assert_eq!(tunnel.remove_app(app_host.clone()), 0);
        assert!(tunnel.signed_app(app_host.clone()).is_none());
        assert!(matches!(
            tunnel.handle.block_on(tunnel.check_update(app_host)),
            Err(TunnelError::Other { .. })
        ));
        // A signed app whose source doesn't answer isn't added.
        let link = format!(
            "kith://add?app={}&src=http://127.0.0.1:1/",
            SecretKey::generate().public().to_z32()
        );
        assert!(matches!(
            tunnel.handle.block_on(tunnel.add_link(link)),
            Err(TunnelError::Unreachable { .. })
        ));
        assert!(tunnel.hosts().is_empty());

        tunnel.stop();
        tunnel.stop();
        assert!(std::net::TcpStream::connect(("127.0.0.1", config.port)).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn installs_bundles() {
        use tunnel_core::kith_proto::{FileEntry, Manifest, SignedManifest};

        let dir = std::env::temp_dir().join(format!("tunnel-ffi-{}", rand_suffix()));
        let app = dir.join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("index.html"), b"<p>hi").unwrap();
        let key = SecretKey::generate();
        let bundle = |version| {
            let manifest = Manifest {
                version,
                fallback: None,
                files: [("/index.html".to_owned(), FileEntry::of(b"<p>hi"))].into(),
                ..Default::default()
            };
            let signed = SignedManifest::sign(&key, manifest).unwrap();
            std::fs::write(app.join("kith.manifest"), signed.as_bytes()).unwrap();
            let out = dir.join(format!("v{version}.kith"));
            tunnel_core::bundle::write(&app, &out).unwrap();
            out.to_string_lossy().into_owned()
        };
        let v1 = bundle(1);

        let info = inspect_bundle(v1.clone()).unwrap();
        let host = host_for(key.public());
        assert_eq!(info.app.host, host);
        assert!(info.app.signed && info.app.source.is_none());
        assert_eq!(
            info.app.saved_link,
            format!("kith://add?app={}", key.public().to_z32())
        );
        assert_eq!((info.version, info.files), (1, 1));
        assert!(matches!(
            inspect_bundle(dir.join("nope.kith").to_string_lossy().into_owned()),
            Err(TunnelError::Other { .. })
        ));
        std::fs::write(dir.join("junk.kith"), b"junk").unwrap();
        assert!(matches!(
            inspect_bundle(dir.join("junk.kith").to_string_lossy().into_owned()),
            Err(TunnelError::InvalidApp { .. })
        ));

        let tunnel = Tunnel::new(
            SecretKey::generate().to_bytes().to_vec(),
            Some(dir.join("storage").to_string_lossy().into_owned()),
        )
        .unwrap();
        let run = |f| tunnel.handle.block_on(f);
        assert_eq!(
            run(tunnel.add_bundle(v1.clone())).unwrap(),
            BundleResult::Installed { version: 1 }
        );
        assert_eq!(tunnel.hosts(), vec![host.clone()]);
        let signed = tunnel.signed_app(host.clone()).unwrap();
        assert_eq!((signed.version, signed.source), (1, None));
        assert!(matches!(
            tunnel.handle.block_on(tunnel.check_update(host.clone())),
            Err(TunnelError::NoSource { .. })
        ));
        assert_eq!(
            run(tunnel.add_bundle(bundle(2))).unwrap(),
            BundleResult::Staged { version: 2 }
        );
        assert_eq!(
            run(tunnel.add_bundle(v1)).unwrap(),
            BundleResult::UpToDate { version: 2 }
        );
        // Another source: a link must be this app's, and a source that
        // doesn't answer changes nothing.
        let other = SecretKey::generate().public();
        for (link, invalid) in [
            (
                format!("kith://add?app={other}&src=https://example.com/"),
                true,
            ),
            (format!("kith://add?app={}", key.public()), true),
            ("http://example.com/".to_owned(), true),
            ("http://127.0.0.1:1/".to_owned(), false),
        ] {
            let got = tunnel
                .handle
                .block_on(tunnel.update_from(host.clone(), link.clone()));
            assert!(
                if invalid {
                    matches!(got, Err(TunnelError::InvalidLink { .. }))
                } else {
                    matches!(got, Err(TunnelError::Unreachable { .. }))
                },
                "{link}: {got:?}"
            );
        }
        let after = tunnel.signed_app(host.clone()).unwrap();
        assert_eq!(after.source, None);
        // The last check is still the one before.
        assert!(matches!(
            after.last_check.unwrap().result,
            CheckResult::Failed {
                reason: UpdateFailure::NoSource,
                ..
            }
        ));

        // Its saved link adds it while it's installed, and not after.
        tunnel
            .handle
            .block_on(tunnel.add_link(info.app.saved_link.clone()))
            .unwrap();
        assert!(tunnel.remove(host));
        assert!(matches!(
            tunnel.handle.block_on(tunnel.add_link(info.app.saved_link)),
            Err(TunnelError::NoSource { .. })
        ));
        tunnel.stop();
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The durations [`ConnectionState`] and [`Tunnel`] document.
    #[test]
    fn documented_durations_match() {
        use tunnel_core::iroh_connector::*;
        let secs = Duration::from_secs;
        assert_eq!(DEFAULT_IDLE_TIMEOUT, secs(5 * 60), "five idle minutes");
        assert_eq!(DEFAULT_SILENCE_TIMEOUT, secs(8));
        assert_eq!(ANSWER_TIMEOUT, secs(3));
        assert_eq!(DEFAULT_DIAL_TIMEOUT, secs(15));
        assert_eq!(DEFAULT_REDIAL_BACKOFF, (secs(2), secs(30)));
        assert_eq!(NOT_PAIRED_RECHECK, secs(3 * 60), "three minutes");
        assert!(PROBE_TIMEOUT > DEFAULT_DIAL_TIMEOUT);
    }

    struct Recorder(Mutex<std::sync::mpsc::Sender<(String, ServerState)>>);

    impl StateListener for Recorder {
        fn on_state(&self, host: String, state: ServerState) {
            lock(&self.0).send((host, state)).ok();
        }
    }

    fn rand_suffix() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
    }
}
