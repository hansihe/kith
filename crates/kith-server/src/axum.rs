//! Serving an axum app over Kith streams, without a local TCP port.

use std::io;

use axum::extract::connect_info::Connected;
use axum::serve::{IncomingStream, Listener};

use crate::{ClientInfo, KithListener, KithStream};

/// ```no_run
/// # async fn run(server: kith_server::KithServer) {
/// use axum::{Router, extract::ConnectInfo, routing::get};
/// use kith_server::ClientInfo;
///
/// let app = Router::new().route(
///     "/",
///     get(|ConnectInfo(client): ConnectInfo<ClientInfo>| async move {
///         format!("hello {}", client.id)
///     }),
/// );
/// axum::serve(
///     server.listener().expect("taken once"),
///     app.into_make_service_with_connect_info::<ClientInfo>(),
/// )
/// .await
/// .unwrap();
/// # }
/// ```
impl Listener for KithListener {
    type Io = KithStream;
    type Addr = ClientInfo;

    async fn accept(&mut self) -> (KithStream, ClientInfo) {
        match KithListener::accept(self).await {
            Some(stream) => stream,
            // axum's listeners can't end. No more streams will come, so
            // wait forever like an idle listener would.
            None => std::future::pending().await,
        }
    }

    /// There is no local address of the [`ClientInfo`] kind; always an
    /// error. Use the endpoint's id instead.
    fn local_addr(&self) -> io::Result<ClientInfo> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a KithListener has no local address; use the endpoint id",
        ))
    }
}

/// Makes `ConnectInfo<ClientInfo>` available to handlers via
/// `into_make_service_with_connect_info::<ClientInfo>()`.
impl Connected<IncomingStream<'_, KithListener>> for ClientInfo {
    fn connect_info(stream: IncomingStream<'_, KithListener>) -> Self {
        stream.remote_addr().clone()
    }
}
