//! Streams handed to the app, one per browser connection.

use std::fmt;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use iroh::EndpointId;
use iroh::endpoint::{RecvStream, SendStream, VarInt};
use kith_proto::ExposedLabel;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;

/// How long a finished stream is kept after it is dropped, so the phone can
/// acknowledge the last bytes. Streams keep their connection alive, and
/// that connection may otherwise be closed as soon as its last handle goes
/// (e.g. when the router shuts down), losing data still in flight.
const LINGER: Duration = Duration::from_secs(5);

/// Who a stream is from. The id is verified: iroh authenticates the phone's
/// key during the handshake, and only allowed phones get streams.
///
/// It identifies the phone, not the page that sent the request: like a
/// cookie, it comes with every request to the app, including ones another
/// site's page triggers (a frame the app embeds, or any page through
/// `kith socks` on a desktop). Check `Origin` on state-changing requests,
/// as for CSRF in any web app: `https://<this server>.alt` for the app's own
/// pages, `https://<from>.alt` when [`from`](Self::from) is set (a backend's
/// requests are same-site, not same-origin). `examples/backend.rs` does
/// this, with CORS.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClientInfo {
    /// The phone's identity for this server.
    pub id: EndpointId,
    /// The app whose pages opened the stream, when this server is one of
    /// that app's backends: the page's origin is `https://<from>.alt`, and
    /// it reached this server at `<server id>.<from>.alt`. `None` when this
    /// server is the app (`<server id>.alt`).
    ///
    /// The phone's claim, from the stream header: as trustworthy as the
    /// phone, without depending on a browser. Each app has its own phone
    /// identity, so `id` already differs per app; this says which app it is.
    pub from: Option<EndpointId>,
    /// What the stream is for when it isn't the app: the label of a host
    /// this server exposes as [`ExposeTarget::Listener`], reached at
    /// `<label>-<server id>.alt` ([`ExposedLabel::host`]). Another site
    /// than the app's, so serve it as another site, not as the app. Never
    /// together with [`from`](Self::from).
    ///
    /// [`ExposeTarget::Listener`]: crate::ExposeTarget::Listener
    pub exposed: Option<ExposedLabel>,
}

/// One browser connection: a bidirectional QUIC stream, after its header.
///
/// Implements tokio's `AsyncRead` and `AsyncWrite`. `shutdown` finishes the
/// send half (the phone sees end of input). Dropping the stream without
/// shutting it down resets it, so the phone sees an abort rather than a
/// clean end.
pub struct KithStream {
    send: Option<SendStream>,
    recv: RecvStream,
    finished: bool,
}

impl KithStream {
    pub(crate) fn new(send: SendStream, recv: RecvStream) -> Self {
        Self {
            send: Some(send),
            recv,
            finished: false,
        }
    }

    /// Resets both halves with `code`.
    pub(crate) fn abort(mut self, code: VarInt) {
        if let Some(mut send) = self.send.take() {
            send.reset(code).ok();
        }
        self.recv.stop(code).ok();
    }

    fn send(&mut self) -> &mut SendStream {
        self.send.as_mut().expect("only taken on drop or abort")
    }
}

impl fmt::Debug for KithStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KithStream")
            .field("id", &self.recv.id())
            .field("finished", &self.finished)
            .finish()
    }
}

impl AsyncRead for KithStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        AsyncRead::poll_read(Pin::new(&mut self.recv), cx, buf)
    }
}

impl AsyncWrite for KithStream {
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

impl Drop for KithStream {
    fn drop(&mut self) {
        let Some(mut send) = self.send.take() else {
            return;
        };
        if !self.finished {
            // Aborted (e.g. the app dropped it mid-response): tell the phone
            // rather than letting it see a clean end of stream.
            send.reset(VarInt::from_u32(0)).ok();
            return;
        }
        // The send half holds a reference to the connection, so keeping it
        // until the phone has acknowledged everything keeps the connection
        // open that long.
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                tokio::time::timeout(LINGER, send.stopped()).await.ok();
            });
        }
    }
}

/// Yields the streams of all allowed phones, from
/// [`KithServer::listener`](crate::KithServer::listener).
///
/// With the `axum` feature this is an `axum::serve::Listener`, with
/// [`ClientInfo`] as the remote address.
#[derive(Debug)]
pub struct KithListener {
    pub(crate) rx: mpsc::Receiver<(KithStream, ClientInfo)>,
}

impl KithListener {
    /// The next stream. `None` once the server is gone (every
    /// [`KithServer`](crate::KithServer) clone, including those held by the
    /// router, has been dropped).
    pub async fn accept(&mut self) -> Option<(KithStream, ClientInfo)> {
        self.rx.recv().await
    }
}
