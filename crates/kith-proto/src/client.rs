//! Phone-side helpers. The phone creates one endpoint per server (with a key
//! from [`derive_client_key`](crate::derive_client_key)) and uses these on it.

use std::time::Duration;

use iroh::endpoint::{
    ClosedStream, ConnectingError, Connection, ConnectionError, RecvStream, SendStream,
};
use iroh::{Endpoint, EndpointAddr};
use tokio::time::timeout;
use tracing::debug;

use crate::close_code::{NOT_PAIRED, OK, PROTOCOL_ERROR};
use crate::{
    ALPN, FrameError, InviteToken, PAIR_ALPN, PairError, PairRequest, PairResponse, StreamHeader,
    Welcome, read_frame, write_frame,
};

/// How long [`connect`] waits for the [`Welcome`] once the handshake is done.
pub const WELCOME_TIMEOUT: Duration = Duration::from_secs(10);

/// How long [`pair`] waits for the server's reply once connected.
pub const PAIR_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    /// The server closed the connection with
    /// [`NOT_PAIRED`](crate::close_code::NOT_PAIRED): this phone isn't on its
    /// allowed list (never paired, or removed). Retrying won't help; pairing
    /// again with a new invite will.
    #[error("not paired with this server")]
    NotPaired,
    /// Could not establish a connection at all.
    #[error("server unreachable: {0}")]
    Unreachable(#[source] iroh::endpoint::ConnectError),
    /// Connected, then the connection closed before it was ready.
    #[error("connection lost: {0}")]
    Connection(#[source] ConnectionError),
    #[error("no welcome from the server within {WELCOME_TIMEOUT:?}")]
    Timeout,
    #[error("protocol error: {0}")]
    Protocol(#[from] FrameError),
}

#[derive(Debug, thiserror::Error)]
pub enum PairClientError {
    /// The server answered and refused the invite.
    #[error("pairing failed: {0}")]
    Rejected(PairError),
    #[error("server unreachable: {0}")]
    Unreachable(#[source] iroh::endpoint::ConnectError),
    /// No connection within the dial timeout given to [`pair`].
    #[error("server unreachable: no answer within {0:?}")]
    NoAnswer(Duration),
    #[error("connection lost: {0}")]
    Connection(#[source] ConnectionError),
    #[error("no reply from the server within {PAIR_TIMEOUT:?}")]
    Timeout,
    #[error("protocol error: {0}")]
    Protocol(#[from] FrameError),
}

#[derive(Debug, thiserror::Error)]
pub enum OpenStreamError {
    #[error("connection lost: {0}")]
    Connection(#[from] ConnectionError),
    #[error("could not send the stream header: {0}")]
    Frame(#[from] FrameError),
}

/// Redeems `token` with `server`, adding this endpoint's id to the server's
/// allowed list. Afterwards [`connect`] works from the same endpoint (the
/// same key) without a token.
///
/// Pairing an already paired endpoint succeeds without using up the invite.
///
/// Connecting may take up to `dial_timeout` (iroh itself would keep trying
/// for about a minute), the reply up to [`PAIR_TIMEOUT`] after that.
pub async fn pair(
    endpoint: &Endpoint,
    server: impl Into<EndpointAddr>,
    token: &InviteToken,
    dial_timeout: Duration,
) -> Result<(), PairClientError> {
    let conn = match timeout(dial_timeout, endpoint.connect(server, PAIR_ALPN)).await {
        Ok(conn) => conn.map_err(PairClientError::Unreachable)?,
        Err(_) => return Err(PairClientError::NoAnswer(dial_timeout)),
    };
    let result = match timeout(PAIR_TIMEOUT, exchange(&conn, token)).await {
        Ok(Ok(response)) => {
            // We are the last to receive data, so closing is safe and lets
            // the server stop waiting.
            conn.close(OK, b"");
            return Result::from(response).map_err(PairClientError::Rejected);
        }
        Ok(Err(e)) => Err(e),
        Err(_) => Err(PairClientError::Timeout),
    };
    // A close by the server explains failures better than the stream error
    // it caused.
    if let Some(reason) = conn.close_reason() {
        return Err(PairClientError::Connection(reason));
    }
    conn.close(PROTOCOL_ERROR, b"pairing failed");
    result
}

async fn exchange(conn: &Connection, token: &InviteToken) -> Result<PairResponse, PairClientError> {
    let (mut send, mut recv) = conn.open_bi().await.map_err(PairClientError::Connection)?;
    write_frame(&mut send, &PairRequest { token: *token }).await?;
    send.finish().map_err(closed_stream)?;
    Ok(read_frame(&mut recv).await?)
}

fn closed_stream(e: ClosedStream) -> FrameError {
    FrameError::Io(e.into())
}

/// Connects to `server` on [`ALPN`] and waits for its [`Welcome`], so the
/// returned connection is ready for [`open_stream`].
///
/// Meant to be called once per app and the connection kept: every browser
/// connection becomes a stream on it.
pub async fn connect(
    endpoint: &Endpoint,
    server: impl Into<EndpointAddr>,
) -> Result<Connection, ConnectError> {
    let conn = endpoint.connect(server, ALPN).await?;
    Ok(wait_for_welcome(conn).await?.0)
}

/// Waits for the [`Welcome`] on a connection the server accepted on
/// [`ALPN`], and returns the connection, ready for [`open_stream`], with
/// the welcome (what the server supports).
///
/// [`connect`] does this; call it directly after connecting yourself, e.g.
/// when offering several ALPNs in one attempt and the server picked
/// [`ALPN`], or to see the welcome. Errors from such a connect convert into
/// [`ConnectError`] with `?`, so a server refusing the phone during the
/// handshake is reported as [`ConnectError::NotPaired`] too.
pub async fn wait_for_welcome(conn: Connection) -> Result<(Connection, Welcome), ConnectError> {
    let result = match timeout(WELCOME_TIMEOUT, read_welcome(&conn)).await {
        Ok(Ok(welcome)) => {
            debug!(
                remote = %conn.remote_id().fmt_short(),
                version = welcome.version,
                exposes = welcome.exposes,
                "kith connection ready"
            );
            return Ok((conn, welcome));
        }
        Ok(Err(e)) => Err(e),
        Err(_) => Err(ConnectError::Timeout),
    };
    if let Some(reason) = conn.close_reason() {
        return Err(connection_error(reason));
    }
    conn.close(PROTOCOL_ERROR, b"no valid welcome");
    result
}

impl From<iroh::endpoint::ConnectError> for ConnectError {
    fn from(e: iroh::endpoint::ConnectError) -> Self {
        match handshake_close_reason(&e) {
            Some(reason) if is_not_paired(reason) => Self::NotPaired,
            _ => Self::Unreachable(e),
        }
    }
}

async fn read_welcome(conn: &Connection) -> Result<Welcome, ConnectError> {
    let mut recv = conn.accept_uni().await.map_err(connection_error)?;
    Ok(read_frame(&mut recv).await?)
}

fn connection_error(reason: ConnectionError) -> ConnectError {
    if is_not_paired(&reason) {
        ConnectError::NotPaired
    } else {
        ConnectError::Connection(reason)
    }
}

fn is_not_paired(reason: &ConnectionError) -> bool {
    matches!(reason, ConnectionError::ApplicationClosed(close) if close.error_code == NOT_PAIRED)
}

/// The server may close the connection before our side of the handshake
/// has finished, in which case the close shows up as a connect error.
fn handshake_close_reason(e: &iroh::endpoint::ConnectError) -> Option<&ConnectionError> {
    use iroh::endpoint::ConnectError as E;
    match e {
        E::Connection { source, .. } => Some(source),
        E::Connecting {
            source: ConnectingError::ConnectionError { source, .. },
            ..
        } => Some(source),
        _ => None,
    }
}

/// Opens a stream for one browser connection on a connection from
/// [`connect`] and sends its header. Raw bytes follow in both directions;
/// finish the send half to signal end of input.
pub async fn open_stream(
    conn: &Connection,
    header: &StreamHeader,
) -> Result<(SendStream, RecvStream), OpenStreamError> {
    let (mut send, recv) = conn.open_bi().await?;
    // QUIC only announces a stream once data is sent on it, so the header
    // also makes the stream visible to a server that waits for the client
    // to speak (as HTTP servers do).
    write_frame(&mut send, header).await?;
    Ok((send, recv))
}
