//! Where SOCKS `CONNECT` requests go.
//!
//! The SOCKS server never looks at the bytes it moves; it only asks a
//! [`Connector`] for a byte stream to `host:port`.
//! [`IrohConnector`](crate::IrohConnector) carries the bytes over iroh.

use std::io;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite};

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
