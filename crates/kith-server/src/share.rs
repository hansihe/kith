//! Serving a signed app's files from this computer, as `kith share` does
//! (feature `share`): [`ShareServer`].

use std::convert::Infallible;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler, RouterBuilder};
use kith_proto::{
    DONE_PATH, Done, FileEntry, InstallSecret, MANIFEST_FILE, SHARE_ALPN, SignedManifest,
};
use percent_encoding::percent_decode_str;
use tokio::sync::broadcast;
use tracing::{debug, warn};

/// How long a phone has to send a request's headers.
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);

/// Largest `POST /done` body read.
const MAX_DONE_LEN: usize = 1024;

/// What phones did, from [`ShareServer::events`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareEvent {
    /// A device installed this version, or staged it for its next page
    /// load. Devices have no identity here: it doesn't say which one.
    Done { version: u64 },
    /// A request without the install secret, or with another one: a code
    /// from before the secret changed.
    Refused,
}

/// Serves one signed app to holders of its install secret. Cheap to
/// clone.
///
/// The endpoint's key is the app's publisher key, so the app's id is also
/// where its source is. Phones connect with [`SHARE_ALPN`] and send
/// HTTP/1.1 on each bi stream, as to an https directory source:
/// `/kith.manifest`, then each listed file by its path. Every request must
/// carry the install secret (`Authorization: Bearer <secret>`); without it
/// the answer is a `403`. After installing or staging a version, a phone
/// sends `POST /done`, which [`ShareServer::events`] reports.
///
/// Files are read from disk when asked for and checked against the
/// manifest, so one changed since signing is refused (a `409`) rather than
/// sent: run `kith share` again to sign it.
///
/// ```no_run
/// # async fn run(key: iroh::SecretKey, manifest: kith_proto::SignedManifest) -> anyhow::Result<()> {
/// use iroh::{Endpoint, endpoint::presets, protocol::Router};
/// use kith_server::{InstallSecret, ShareServer};
///
/// let endpoint = Endpoint::builder(presets::N0).secret_key(key).bind().await?;
/// let share = ShareServer::new(manifest, "dist", InstallSecret::generate());
/// let router = share.register(Router::builder(endpoint)).spawn();
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct ShareServer {
    inner: Arc<Inner>,
}

struct Inner {
    manifest: SignedManifest,
    /// The directory the manifest's paths are under.
    root: PathBuf,
    secret: InstallSecret,
    events: broadcast::Sender<ShareEvent>,
}

impl fmt::Debug for ShareServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShareServer")
            .field("manifest", &self.inner.manifest)
            .field("root", &self.inner.root)
            .finish_non_exhaustive()
    }
}

impl ShareServer {
    /// Serves `manifest`, with each listed path's file under `root`, to
    /// requests that carry `secret`. The endpoint it is registered on
    /// should have the manifest's key, which phones dial.
    pub fn new(manifest: SignedManifest, root: impl Into<PathBuf>, secret: InstallSecret) -> Self {
        Self {
            inner: Arc::new(Inner {
                manifest,
                root: root.into(),
                secret,
                events: broadcast::channel(64).0,
            }),
        }
    }

    /// What phones do from now on. A receiver that falls behind misses
    /// events (`Lagged`).
    pub fn events(&self) -> broadcast::Receiver<ShareEvent> {
        self.inner.events.subscribe()
    }

    /// The [`ProtocolHandler`] for [`SHARE_ALPN`].
    pub fn protocol(&self) -> ShareProtocol {
        ShareProtocol(self.clone())
    }

    /// Adds [`protocol`](Self::protocol) to `builder` under [`SHARE_ALPN`].
    pub fn register(&self, builder: RouterBuilder) -> RouterBuilder {
        builder.accept(SHARE_ALPN, self.protocol())
    }

    async fn serve_connection(&self, connection: Connection) {
        let remote = connection.remote_id();
        debug!(remote = %remote.fmt_short(), "share connection");
        while let Ok((send, recv)) = connection.accept_bi().await {
            let server = self.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |req| {
                    let server = server.clone();
                    async move { Ok::<_, Infallible>(server.respond(req).await) }
                });
                let io = TokioIo::new(tokio::io::join(recv, send));
                let result = hyper::server::conn::http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(HEADER_TIMEOUT)
                    .serve_connection(io, service)
                    .await;
                if let Err(e) = result {
                    debug!("share stream: {e}");
                }
            });
        }
    }

    async fn respond(&self, req: Request<Incoming>) -> Response<Full<Bytes>> {
        let inner = &self.inner;
        let authorized = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(InstallSecret::from_bearer)
            .is_some_and(|s| s.matches(&inner.secret));
        if !authorized {
            inner.events.send(ShareEvent::Refused).ok();
            return text(
                StatusCode::FORBIDDEN,
                "This needs the app's install secret.\n",
            );
        }
        if req.method() == Method::POST && req.uri().path() == DONE_PATH {
            let body = Limited::new(req.into_body(), MAX_DONE_LEN).collect().await;
            let done = body
                .ok()
                .and_then(|b| serde_json::from_slice::<Done>(&b.to_bytes()).ok());
            return match done {
                Some(Done { version }) => {
                    inner.events.send(ShareEvent::Done { version }).ok();
                    let mut res = Response::new(Full::default());
                    *res.status_mut() = StatusCode::NO_CONTENT;
                    res
                }
                None => text(StatusCode::BAD_REQUEST, "Expected {\"version\": N}.\n"),
            };
        }
        if req.method() != Method::GET && req.method() != Method::HEAD {
            let mut res = text(StatusCode::METHOD_NOT_ALLOWED, "Only GET and HEAD.\n");
            res.headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
            return res;
        }
        let Ok(path) = percent_decode_str(req.uri().path()).decode_utf8() else {
            return text(StatusCode::NOT_FOUND, "Not found.\n");
        };
        if path.strip_prefix('/') == Some(MANIFEST_FILE) {
            let raw = inner.manifest.as_bytes();
            let etag = format!("\"{}\"", FileEntry::of(raw).hex());
            let matches = req
                .headers()
                .get(header::IF_NONE_MATCH)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.split(',').any(|t| t.trim() == etag || t.trim() == "*"));
            let mut res = if matches {
                let mut res = Response::new(Full::default());
                *res.status_mut() = StatusCode::NOT_MODIFIED;
                res
            } else {
                let mut res = Response::new(Full::new(Bytes::copy_from_slice(raw)));
                res.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/plain; charset=utf-8"),
                );
                res
            };
            let headers = res.headers_mut();
            headers.insert(header::ETAG, HeaderValue::from_str(&etag).expect("hex"));
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            return res;
        }
        let Some(entry) = inner.manifest.manifest().files.get(&*path) else {
            return text(StatusCode::NOT_FOUND, "Not found.\n");
        };
        // Listed paths are checked: no `..`, empty or `.` segments.
        let file = inner.root.join(path.trim_start_matches('/'));
        let bytes = match tokio::fs::read(&file).await {
            Ok(bytes) => bytes,
            Err(e) => {
                warn!(path = %path, "reading {}: {e}", file.display());
                return text(StatusCode::NOT_FOUND, "The file is gone.\n");
            }
        };
        if FileEntry::of(&bytes) != *entry {
            warn!(path = %path, "changed since it was signed: run `kith share` again");
            return text(
                StatusCode::CONFLICT,
                "The file changed since it was signed.\n",
            );
        }
        let mut res = Response::new(Full::new(Bytes::from(bytes)));
        res.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        res
    }
}

fn text(status: StatusCode, body: &'static str) -> Response<Full<Bytes>> {
    let mut res = Response::new(Full::new(Bytes::from_static(body.as_bytes())));
    *res.status_mut() = status;
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    res
}

/// [`ProtocolHandler`] for [`SHARE_ALPN`], from [`ShareServer::protocol`].
#[derive(Debug, Clone)]
pub struct ShareProtocol(ShareServer);

impl ProtocolHandler for ShareProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        self.0.serve_connection(connection).await;
        Ok(())
    }
}
