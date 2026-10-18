//! Where SOCKS `CONNECT` requests go.
//!
//! The SOCKS server never looks at the bytes it moves; it only asks a
//! [`Connector`] for a byte stream to `host:port`. [`DirectConnector`]
//! (plain TCP to a mapped address) tests the browser side without iroh;
//! [`IrohConnector`](crate::IrohConnector) carries the bytes over iroh.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::RwLock;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

/// A bidirectional byte stream returned by a connector.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

pub type BoxStream = Box<dyn Stream>;

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("no mapping for host {0:?}")]
    UnknownHost(String),
    /// The server refuses this phone: not on its allowed list (never
    /// paired, or removed). Retrying won't help; pairing again will.
    #[error("not paired with this server")]
    NotPaired,
    #[error("connection refused: {0}")]
    Refused(#[source] io::Error),
    #[error("unreachable: {0:#}")]
    Unreachable(#[source] anyhow::Error),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[async_trait]
pub trait Connector: Send + Sync + 'static {
    /// Opens a stream to `host:port`. `host` is already normalised by
    /// [`normalize_host`].
    async fn connect(&self, host: &str, port: u16) -> Result<BoxStream, ConnectError>;
}

/// Lowercases a hostname and strips a trailing dot, so `MyApp.alt.` and
/// `myapp.alt` map to the same entry.
pub fn normalize_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// Thread-safe hostname → target table, editable while the server runs.
#[derive(Debug)]
pub struct HostMap<T> {
    entries: RwLock<HashMap<String, T>>,
}

impl<T> Default for HostMap<T> {
    fn default() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
        }
    }
}

impl<T: Clone> HostMap<T> {
    pub fn insert(&self, host: &str, target: T) -> Option<T> {
        self.entries
            .write()
            .unwrap()
            .insert(normalize_host(host), target)
    }

    pub fn remove(&self, host: &str) -> Option<T> {
        self.entries.write().unwrap().remove(&normalize_host(host))
    }

    pub fn get(&self, host: &str) -> Option<T> {
        self.entries
            .read()
            .unwrap()
            .get(&normalize_host(host))
            .cloned()
    }

    pub fn hosts(&self) -> Vec<String> {
        self.entries.read().unwrap().keys().cloned().collect()
    }
}

/// Connects mapped hostnames straight to a local TCP address, ignoring the
/// requested port. Used for testing the browser side without iroh.
#[derive(Debug, Default)]
pub struct DirectConnector {
    pub hosts: HostMap<SocketAddr>,
}

#[async_trait]
impl Connector for DirectConnector {
    async fn connect(&self, host: &str, _port: u16) -> Result<BoxStream, ConnectError> {
        let addr = self
            .hosts
            .get(host)
            .ok_or_else(|| ConnectError::UnknownHost(host.to_owned()))?;
        let stream = TcpStream::connect(addr).await.map_err(|e| match e.kind() {
            io::ErrorKind::ConnectionRefused => ConnectError::Refused(e),
            _ => ConnectError::Other(e.into()),
        })?;
        stream.set_nodelay(true).ok();
        Ok(Box::new(stream))
    }
}
