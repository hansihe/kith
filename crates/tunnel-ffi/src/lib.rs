//! Android bindings for the browser-side tunnel, generated with uniffi
//! (proc-macro mode, Kotlin through JNA).
//!
//! [`Tunnel`] is the whole proxy in one object: a tokio runtime, an
//! [`IrohConnector`] keyed by the phone's master secret, and a loopback
//! SOCKS5 server with random credentials in front of it. The app hands the
//! [`ProxyConfig`] to the browser extension and adds apps by link.
//!
//! On Android, call `KithNative.installContext` (see [`android`]) before
//! creating a [`Tunnel`], so iroh reads the system's DNS servers.

#[cfg(target_os = "android")]
mod android;
mod logging;

use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::runtime::{Handle, Runtime};
use tokio::task::JoinHandle;
use tracing::{info, warn};
use tunnel_core::iroh::EndpointId;
use tunnel_core::kith_proto::{AddLink, PairClientError, PairError};
use tunnel_core::{
    AddLinkError, ConnectError, Credentials, IrohConnector, Probe, SocksServer, host_for,
    id_from_host,
};

pub use logging::init_logging;

uniffi::setup_scaffolding!();

/// How long adding an app (pairing included) may take before it counts as
/// unreachable.
const ADD_TIMEOUT: Duration = Duration::from_secs(30);

/// How long [`Tunnel::probe`] waits for an answer.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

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
    pub username: String,
    pub password: String,
}

/// What a link says, for the confirmation screen and the app list.
#[derive(Debug, Clone, uniffi::Record)]
pub struct LinkInfo {
    /// The app's host, `<endpoint id>.alt`: its origin, so the key the app
    /// list uses.
    pub host: String,
    /// The endpoint id in z-base-32 (the host's label), for fingerprints.
    pub endpoint_id: String,
    /// Whether adding pairs first.
    pub has_invite: bool,
    /// The link without its invite, in canonical `kith://add` form: what to
    /// keep for adding the app again. Invites are single-use, so they are
    /// spent once added.
    pub saved_link: String,
}

/// Parses a link (anything [`Tunnel::add_link`] accepts) without adding it.
#[uniffi::export]
pub fn inspect_link(link: String) -> Result<LinkInfo, TunnelError> {
    let mut link = parse_link(&link)?;
    let id = link.addr().id;
    let has_invite = link.invite.take().is_some();
    Ok(LinkInfo {
        host: host_for(id),
        endpoint_id: id.to_z32(),
        has_invite,
        saved_link: link.to_string(),
    })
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

/// Errors the UI can act on. `detail` is for logs, not for users.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum TunnelError {
    /// Not a `kith://add` link, ticket, endpoint id or `<id>.alt` host.
    #[error("invalid link: {detail}")]
    InvalidLink { detail: String },
    /// The server answered and refused the invite.
    #[error("pairing refused: {reason:?}")]
    PairingRefused { reason: PairRefusal },
    /// The server doesn't know this phone: pair again with a new invite.
    #[error("not paired with this server")]
    NotPaired,
    /// No answer from the server (offline, or no path to it).
    #[error("unreachable: {detail}")]
    Unreachable { detail: String },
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
                | PairClientError::Connection(_)
                | PairClientError::Timeout),
            ) => Self::Unreachable {
                detail: e.to_string(),
            },
            e => Self::other(format!("{e:#}")),
        }
    }
}

impl From<ConnectError> for TunnelError {
    fn from(e: ConnectError) -> Self {
        match e {
            ConnectError::NotPaired => Self::NotPaired,
            ConnectError::Unreachable(_) | ConnectError::Refused(_) => Self::Unreachable {
                detail: e.to_string(),
            },
            e => Self::other(format!("{e:#}")),
        }
    }
}

/// The in-app proxy: SOCKS5 on 127.0.0.1 in front of iroh.
///
/// Create one per process. Each app is reached from its own iroh endpoint,
/// keyed from the master secret and the app's endpoint id, so the secret
/// must stay the same across launches or every pairing is lost.
#[derive(uniffi::Object)]
pub struct Tunnel {
    /// `None` once stopped.
    runtime: Mutex<Option<Runtime>>,
    handle: Handle,
    connector: Arc<IrohConnector>,
    server: Mutex<Option<JoinHandle<()>>>,
    proxy: ProxyConfig,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[uniffi::export]
impl Tunnel {
    /// Starts the runtime and the SOCKS server. `master` is the phone's
    /// 32-byte master secret.
    #[uniffi::constructor]
    pub fn new(master: Vec<u8>) -> Result<Arc<Self>, TunnelError> {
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

        let connector = Arc::new(IrohConnector::with_n0(master));
        let creds = Credentials::random();
        let server = runtime
            .block_on(SocksServer::bind(
                "127.0.0.1:0".parse().expect("valid address"),
                Some(creds.clone()),
                connector.clone(),
            ))
            .map_err(|e| TunnelError::other(format!("binding the SOCKS server: {e}")))?;
        let port = server.local_addr().map_err(TunnelError::other)?.port();
        let server = runtime.spawn(async move {
            if let Err(e) = server.serve().await {
                warn!("SOCKS server stopped: {e}");
            }
        });
        info!(port, "tunnel started");
        Ok(Arc::new(Self {
            runtime: Mutex::new(Some(runtime)),
            handle,
            connector,
            server: Mutex::new(Some(server)),
            proxy: ProxyConfig {
                port,
                username: creds.username,
                password: creds.password,
            },
        }))
    }

    pub fn proxy_config(&self) -> ProxyConfig {
        self.proxy.clone()
    }

    /// Adds an app from a `kith://add?...` link, a ticket, an endpoint id
    /// or a `<id>.alt` host, and returns its host. With an invite in the
    /// link this pairs first; otherwise the server picks paired or open
    /// mode on the first connection.
    pub async fn add_link(&self, link: String) -> Result<String, TunnelError> {
        let link = parse_link(&link)?;
        let id = link.addr().id;
        let connector = self.connector.clone();
        let host = self
            .handle
            .spawn(async move {
                match tokio::time::timeout(ADD_TIMEOUT, connector.add_link(&link)).await {
                    Ok(result) => result.map_err(TunnelError::from),
                    Err(_) => Err(TunnelError::Unreachable {
                        detail: format!("no answer within {ADD_TIMEOUT:?}"),
                    }),
                }
            })
            .await
            .map_err(|e| TunnelError::other(format!("tunnel stopped ({e})")))?
            .inspect_err(|e| warn!(remote = %id.fmt_short(), "adding app failed: {e}"))?;
        info!(%host, me = %self.connector.client_id(id).fmt_short(), "app added");
        Ok(host)
    }

    /// Checks whether the server behind `link` (anything [`add_link`]
    /// accepts, e.g. a saved app's host) answers and lets this phone in.
    /// Reuses a registered app's endpoint and live connection; an app that
    /// isn't registered is dialled from a temporary endpoint. Any invite in
    /// the link is ignored. Gives up after 10 s. Only fails for a link that
    /// doesn't parse.
    ///
    /// [`add_link`]: Self::add_link
    pub async fn probe(&self, link: String) -> Result<ProbeResult, TunnelError> {
        let addr = parse_link(&link)?.addr().clone();
        let id = addr.id;
        let connector = self.connector.clone();
        let result = self
            .handle
            .spawn(async move {
                match tokio::time::timeout(PROBE_TIMEOUT, connector.probe(addr)).await {
                    Ok(probe) => probe.into(),
                    Err(_) => ProbeResult::Unreachable {
                        reason: format!("no answer within {}s", PROBE_TIMEOUT.as_secs()),
                    },
                }
            })
            .await
            .map_err(|e| TunnelError::other(format!("tunnel stopped ({e})")))?;
        info!(remote = %id.fmt_short(), ?result, "probe");
        Ok(result)
    }

    /// Unregisters an app and closes this phone's endpoint for it. Returns
    /// whether it was registered.
    pub fn remove(&self, host: String) -> bool {
        let Some(id) = id_from_host(&host) else {
            return false;
        };
        // The connector closes the endpoint on the current runtime.
        let _guard = self.handle.enter();
        self.connector.remove(id)
    }

    /// Hosts of all registered apps, in no particular order.
    pub fn hosts(&self) -> Vec<String> {
        self.connector.hosts()
    }

    /// Call when the system reports a network change: iroh can't see those
    /// on Android. Returns at once; the endpoints rebind in the background.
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

impl Drop for Tunnel {
    fn drop(&mut self) {
        if let Some(runtime) = lock(&self.runtime).take() {
            // Drop may run on any thread, even a runtime's, where blocking
            // would panic.
            runtime.shutdown_background();
        }
    }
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
    fn tunnel_lifecycle() {
        assert!(Tunnel::new(vec![0; 31]).is_err());

        let tunnel = Tunnel::new(SecretKey::generate().to_bytes().to_vec()).unwrap();
        let config = tunnel.proxy_config();
        assert_ne!(config.port, 0);
        assert!(!config.username.is_empty() && !config.password.is_empty());
        std::net::TcpStream::connect(("127.0.0.1", config.port)).unwrap();

        // A bare id registers without dialling.
        let id = SecretKey::generate().public();
        let host = tunnel
            .handle
            .block_on(tunnel.add_link(id.to_string()))
            .unwrap();
        assert_eq!(host, host_for(id));
        assert_eq!(tunnel.hosts(), vec![host.clone()]);
        tunnel.network_changed();
        assert!(matches!(
            tunnel.handle.block_on(tunnel.probe("nope".into())),
            Err(TunnelError::InvalidLink { .. })
        ));
        assert!(tunnel.remove(host.clone()));
        assert!(!tunnel.remove(host));
        assert!(tunnel.hosts().is_empty());

        tunnel.stop();
        tunnel.stop();
        assert!(std::net::TcpStream::connect(("127.0.0.1", config.port)).is_err());
    }
}
