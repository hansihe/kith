//! Forwarding streams to a plain TCP server.

use std::io;
use std::net::SocketAddr;

use kith_proto::close_code::UNAVAILABLE;
use tokio::io::copy_bidirectional;
use tokio::net::TcpStream;
use tracing::{debug, warn};

use crate::{KithListener, KithStream};

/// Forwards every stream to a fresh TCP connection to `upstream`, until the
/// server is gone. Half-close passes through in both directions: when one
/// side finishes sending, the other side's write half is shut down.
///
/// If `upstream` refuses the connection, the stream is reset, so the
/// browser sees a failed connection rather than an empty response.
///
/// Streams for exposed hosts ([`ClientInfo::exposed`](crate::ClientInfo::exposed))
/// are refused: `upstream` is the app, and would serve itself there. Expose
/// TCP servers as [`ExposeTarget::Tcp`](crate::ExposeTarget::Tcp).
pub async fn proxy_to_tcp(mut listener: KithListener, upstream: SocketAddr) {
    while let Some((stream, client)) = listener.accept().await {
        if let Some(label) = &client.exposed {
            // The upstream is the app; it would serve itself at another site.
            warn!(%label, "proxy_to_tcp refuses exposed streams; expose the target as ExposeTarget::Tcp instead");
            stream.abort(UNAVAILABLE);
            continue;
        }
        tokio::spawn(async move {
            match forward(stream, upstream).await {
                Ok((up, down)) => {
                    debug!(client = %client.id.fmt_short(), up, down, "stream done");
                }
                Err(e) => debug!(client = %client.id.fmt_short(), "stream failed: {e}"),
            }
        });
    }
}

pub(crate) async fn forward(
    mut stream: KithStream,
    upstream: SocketAddr,
) -> io::Result<(u64, u64)> {
    let mut tcp = TcpStream::connect(upstream).await?;
    // Requests and responses are often small; don't hold them back.
    tcp.set_nodelay(true).ok();
    copy_bidirectional(&mut stream, &mut tcp).await
}
