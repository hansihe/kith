//! Minimal SOCKS5 server (RFC 1928 + RFC 1929).
//!
//! Supported: `CONNECT` to a domain name (`ATYP 0x03`), with either no auth
//! or username/password auth. Everything else is rejected. Once a request is
//! accepted the server just copies bytes both ways, half-closing each
//! direction independently, so HTTP bodies, WebSockets and streaming work
//! without the proxy understanding any of it. With a [`LocalCa`] it serves
//! port 443 only and ends TLS first ([`SocksServer::with_tls`]).
//!
//! The listener should only ever be bound to loopback. Any app on the device
//! can reach a loopback port, so production use should always set
//! [`Credentials`].

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tracing::{debug, warn};

use crate::connector::{ConnectError, Connector, normalize_host};
use crate::tls::LocalCa;

const VERSION: u8 = 0x05;
const AUTH_VERSION: u8 = 0x01;

const METHOD_NO_AUTH: u8 = 0x00;
const METHOD_USER_PASS: u8 = 0x02;
const METHOD_NONE_ACCEPTABLE: u8 = 0xff;

const CMD_CONNECT: u8 = 0x01;
const ATYP_DOMAIN: u8 = 0x03;

/// SOCKS5 reply codes (RFC 1928 §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Reply {
    Succeeded = 0x00,
    GeneralFailure = 0x01,
    NotAllowed = 0x02,
    HostUnreachable = 0x04,
    ConnectionRefused = 0x05,
    CommandNotSupported = 0x07,
    AddressTypeNotSupported = 0x08,
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Username/password required from SOCKS clients.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

impl Credentials {
    /// Fresh random credentials, intended to be generated once per app launch
    /// and handed to the browser extension.
    pub fn random() -> Self {
        Self {
            username: random_hex(8),
            password: random_hex(16),
        }
    }

    fn matches(&self, username: &[u8], password: &[u8]) -> bool {
        // Evaluate both so timing doesn't reveal which one was wrong.
        let user_ok = constant_time_eq(self.username.as_bytes(), username);
        let pass_ok = constant_time_eq(self.password.as_bytes(), password);
        user_ok & pass_ok
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

fn random_hex(bytes: usize) -> String {
    (0..bytes)
        .map(|_| format!("{:02x}", rand::random::<u8>()))
        .collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub struct SocksServer {
    listener: TcpListener,
    auth: Option<Arc<Credentials>>,
    connector: Arc<dyn Connector>,
    tls: Option<Arc<LocalCa>>,
}

impl SocksServer {
    /// Binds the listener. Pass port 0 to get an ephemeral port, then read it
    /// back with [`SocksServer::local_addr`].
    pub async fn bind(
        addr: SocketAddr,
        auth: Option<Credentials>,
        connector: Arc<dyn Connector>,
    ) -> io::Result<Self> {
        if !addr.ip().is_loopback() {
            warn!(%addr, "SOCKS server bound to a non-loopback address");
        }
        Ok(Self {
            listener: TcpListener::bind(addr).await?,
            auth: auth.map(Arc::new),
            connector,
            tls: None,
        })
    }

    /// Serves `https` only: ends TLS for `CONNECT host:443` with a leaf from
    /// `ca`, and gives the connector the plain bytes. Any other port is
    /// refused, so each host has one origin (`https://host`).
    pub fn with_tls(mut self, ca: Arc<LocalCa>) -> Self {
        self.tls = Some(ca);
        self
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Accepts connections until the future is dropped. Dropping it (or
    /// aborting the task running it) also tears down every open tunnel.
    pub async fn serve(self) -> io::Result<()> {
        let mut tasks = JoinSet::new();
        loop {
            tokio::select! {
                accepted = self.listener.accept() => {
                    let (stream, peer) = match accepted {
                        Ok(conn) => conn,
                        Err(e) => {
                            // Usually fd exhaustion; back off rather than spin.
                            warn!("accept failed: {e}");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    };
                    let auth = self.auth.clone();
                    let connector = self.connector.clone();
                    let tls = self.tls.clone();
                    tasks.spawn(async move {
                        if let Err(e) = handle(stream, auth.as_deref(), &*connector, tls.as_deref()).await {
                            debug!(%peer, "socks connection ended: {e:#}");
                        }
                    });
                }
                // Reap finished tasks so the set doesn't grow forever.
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }
    }
}

async fn handle(
    mut client: TcpStream,
    auth: Option<&Credentials>,
    connector: &dyn Connector,
    tls: Option<&LocalCa>,
) -> anyhow::Result<()> {
    client.set_nodelay(true).ok();
    let (host, port) = match timeout(HANDSHAKE_TIMEOUT, handshake(&mut client, auth)).await {
        Ok(result) => result?,
        Err(_) => anyhow::bail!("handshake timed out"),
    };
    let acceptor = match tls {
        Some(_) if port != 443 => {
            send_reply(&mut client, Reply::NotAllowed).await?;
            anyhow::bail!("{host}:{port}: only https (port 443) is served");
        }
        Some(ca) => match ca.acceptor(&host) {
            Ok(acceptor) => Some(acceptor),
            Err(e) => {
                send_reply(&mut client, Reply::NotAllowed).await?;
                return Err(e);
            }
        },
        None => None,
    };

    let upstream = match timeout(CONNECT_TIMEOUT, connector.connect(&host, port)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => {
            let code = match e {
                ConnectError::UnknownHost(_) | ConnectError::Unreachable(_) => {
                    Reply::HostUnreachable
                }
                ConnectError::NotPaired => Reply::NotAllowed,
                ConnectError::Refused(_) => Reply::ConnectionRefused,
                ConnectError::Other(_) => Reply::GeneralFailure,
            };
            warn!(%host, port, "CONNECT failed: {e}");
            send_reply(&mut client, code).await?;
            return Ok(());
        }
        Err(_) => {
            warn!(%host, port, "CONNECT timed out");
            send_reply(&mut client, Reply::HostUnreachable).await?;
            return Ok(());
        }
    };

    send_reply(&mut client, Reply::Succeeded).await?;
    debug!(%host, port, "tunnel open");

    let mut upstream = upstream;
    let (up, down) = match acceptor {
        Some(acceptor) => {
            let mut client = acceptor.accept(client).await?;
            copy_bidirectional(&mut client, &mut upstream).await?
        }
        None => copy_bidirectional(&mut client, &mut upstream).await?,
    };
    debug!(%host, port, bytes_up = up, bytes_down = down, "tunnel closed");
    Ok(())
}

/// Runs method negotiation, auth and the request. On success returns the
/// requested host and port; the caller still owes the client a reply.
async fn handshake(
    client: &mut TcpStream,
    auth: Option<&Credentials>,
) -> anyhow::Result<(String, u16)> {
    // Method negotiation: VER NMETHODS METHODS...
    let [ver, nmethods] = read_array(client).await?;
    anyhow::ensure!(ver == VERSION, "unsupported SOCKS version {ver}");
    let mut methods = vec![0; nmethods as usize];
    client.read_exact(&mut methods).await?;

    let wanted = if auth.is_some() {
        METHOD_USER_PASS
    } else {
        METHOD_NO_AUTH
    };
    if !methods.contains(&wanted) {
        client.write_all(&[VERSION, METHOD_NONE_ACCEPTABLE]).await?;
        anyhow::bail!("client offered {methods:?}, need {wanted:#04x}");
    }
    client.write_all(&[VERSION, wanted]).await?;

    // RFC 1929: VER ULEN UNAME PLEN PASSWD
    if let Some(creds) = auth {
        let [ver, ulen] = read_array(client).await?;
        anyhow::ensure!(ver == AUTH_VERSION, "unsupported auth version {ver}");
        let mut username = vec![0; ulen as usize];
        client.read_exact(&mut username).await?;
        let [plen] = read_array(client).await?;
        let mut password = vec![0; plen as usize];
        client.read_exact(&mut password).await?;

        if !creds.matches(&username, &password) {
            client.write_all(&[AUTH_VERSION, 0x01]).await?;
            anyhow::bail!("bad credentials");
        }
        client.write_all(&[AUTH_VERSION, 0x00]).await?;
    }

    // Request: VER CMD RSV ATYP DST.ADDR DST.PORT
    let [ver, cmd, _rsv, atyp] = read_array(client).await?;
    anyhow::ensure!(ver == VERSION, "unsupported SOCKS version {ver}");
    if cmd != CMD_CONNECT {
        send_reply(client, Reply::CommandNotSupported).await?;
        anyhow::bail!("unsupported command {cmd:#04x}");
    }
    if atyp != ATYP_DOMAIN {
        // IP literals mean the browser resolved the name itself (proxyDNS
        // off), which we never want for *.alt.
        send_reply(client, Reply::AddressTypeNotSupported).await?;
        anyhow::bail!("unsupported address type {atyp:#04x}");
    }
    let [len] = read_array(client).await?;
    let mut host = vec![0; len as usize];
    client.read_exact(&mut host).await?;
    let port = u16::from_be_bytes(read_array(client).await?);

    let Ok(host) = String::from_utf8(host) else {
        send_reply(client, Reply::HostUnreachable).await?;
        anyhow::bail!("hostname is not UTF-8");
    };
    Ok((normalize_host(&host), port))
}

async fn send_reply(client: &mut TcpStream, reply: Reply) -> io::Result<()> {
    // BND.ADDR/BND.PORT are meaningless here; report 0.0.0.0:0.
    client
        .write_all(&[VERSION, reply as u8, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
}

async fn read_array<const N: usize>(stream: &mut TcpStream) -> io::Result<[u8; N]> {
    let mut buf = [0; N];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}
