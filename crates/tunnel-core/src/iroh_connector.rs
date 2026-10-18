//! Carries SOCKS connections to iroh endpoints.
//!
//! Every app is one iroh endpoint, reached at `<z-base-32 endpoint id>.iroh`.
//! The hostname is derived from the key, so the browser origin (and with it
//! cookies, storage and service workers) is tied to the server's identity.
//! z-base-32 is the encoding pkarr uses; 52 characters fits a DNS label.
//!
//! Only [`Protocol::Dumbpipe`] exists so far: the protocol spoken by
//! `dumbpipe listen-tcp`, which forwards each stream to one local TCP port.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tracing::debug;

use crate::connector::{BoxStream, ConnectError, Connector, HostMap, normalize_host};

/// ALPN of dumbpipe (`dumbpipe::ALPN`).
pub const DUMBPIPE_ALPN: &[u8] = b"DUMBPIPEV0";

/// Sent by the dialling side on every new dumbpipe stream
/// (`dumbpipe::HANDSHAKE`). QUIC only announces a stream to the peer once
/// data is sent on it, and an HTTP client may wait for the server to speak
/// first.
pub const DUMBPIPE_HANDSHAKE: [u8; 5] = *b"hello";

/// How long a finished stream keeps its connection open so the peer can
/// acknowledge the last bytes. Dropping the last handle closes the
/// connection immediately, which could otherwise lose data still in flight.
const LINGER: Duration = Duration::from_secs(5);

const TLD: &str = ".iroh";

/// The hostname for an endpoint: `<z-base-32 id>.iroh`.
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
}

#[derive(Debug, Clone)]
struct Target {
    addr: EndpointAddr,
    protocol: Protocol,
}

/// Connects registered `*.iroh` hosts to their endpoints. Unregistered hosts
/// are refused even if the label is a valid endpoint id.
pub struct IrohConnector {
    endpoint: Endpoint,
    targets: HostMap<Target>,
}

impl IrohConnector {
    pub fn new(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            targets: HostMap::default(),
        }
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Registers an endpoint and returns its hostname. Relay URLs and direct
    /// addresses in `addr` (e.g. from a ticket) are dial hints; with a bare
    /// id the endpoint's address lookup has to find it.
    pub fn add(&self, addr: impl Into<EndpointAddr>, protocol: Protocol) -> String {
        let addr = addr.into();
        let host = host_for(addr.id);
        self.targets.insert(&host, Target { addr, protocol });
        host
    }

    pub fn remove(&self, id: EndpointId) -> bool {
        self.targets.remove(&host_for(id)).is_some()
    }

    pub fn hosts(&self) -> Vec<String> {
        self.targets.hosts()
    }
}

#[async_trait]
impl Connector for IrohConnector {
    async fn connect(&self, host: &str, _port: u16) -> Result<BoxStream, ConnectError> {
        let target = self
            .targets
            .get(host)
            .ok_or_else(|| ConnectError::UnknownHost(host.to_owned()))?;
        match target.protocol {
            Protocol::Dumbpipe => self.connect_dumbpipe(target.addr).await,
        }
    }
}

impl IrohConnector {
    async fn connect_dumbpipe(&self, addr: EndpointAddr) -> Result<BoxStream, ConnectError> {
        let id = addr.id;
        let started = Instant::now();
        // dumbpipe accepts a single stream per connection, so every SOCKS
        // connection gets its own iroh connection.
        let conn = self
            .endpoint
            .connect(addr, DUMBPIPE_ALPN)
            .await
            .map_err(|e| ConnectError::Unreachable(e.into()))?;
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
            "dumbpipe stream open"
        );
        Ok(Box::new(IrohStream {
            send: Some(send),
            recv,
            conn: Some(conn),
            finished: false,
        }))
    }
}

/// One bidirectional QUIC stream plus the connection it lives on.
struct IrohStream {
    send: Option<SendStream>,
    recv: RecvStream,
    conn: Option<Connection>,
    finished: bool,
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

impl IrohStream {
    fn send(&mut self) -> &mut SendStream {
        self.send.as_mut().expect("only taken on drop")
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
        let (Some(mut send), Some(conn)) = (self.send.take(), self.conn.take()) else {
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
                drop(conn);
            });
        }
    }
}
