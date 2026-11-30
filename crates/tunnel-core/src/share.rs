//! The client side of an app shared from a computer (`kith share`, see
//! [`kith_proto::SHARE_ALPN`]): HTTP/1.1 over iroh to the endpoint with the
//! app's key, with the install secret on every request.

use std::io;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointAddr, PublicKey};
use kith_proto::{
    DONE_PATH, Done, InstallSecret, MANIFEST_FILE, MAX_MANIFEST_LEN, SHARE_ALPN, SignedManifest,
};
use tracing::debug;

use crate::host_for;
use crate::signed::SignedAppError;

/// How long connecting to the computer may take: it is often off, and
/// nothing should wait long for it.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// A connection to the computer sharing an app.
#[derive(Debug, Clone)]
pub struct ShareClient {
    /// Kept: an endpoint dropped aborts its connections.
    endpoint: Endpoint,
    connection: Connection,
    app: PublicKey,
    secret: InstallSecret,
}

impl ShareClient {
    /// Connects from `endpoint` to the computer sharing the app at `addr`
    /// (its id alone, for address lookup to find), within
    /// [`CONNECT_TIMEOUT`].
    pub async fn connect(
        endpoint: &Endpoint,
        addr: impl Into<EndpointAddr>,
        secret: InstallSecret,
    ) -> Result<Self, SignedAppError> {
        let addr = addr.into();
        let app = addr.id;
        let connecting = endpoint.connect(addr, SHARE_ALPN);
        let connection = match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
            Ok(Ok(connection)) => connection,
            Ok(Err(e)) => return Err(unreachable(app, format!("{e:#}"))),
            Err(_) => return Err(unreachable(app, "no answer".into())),
        };
        Ok(Self {
            endpoint: endpoint.clone(),
            connection,
            app,
            secret,
        })
    }

    /// Sends a request for `path` on a stream of its own.
    async fn send(
        &self,
        method: Method,
        path: &str,
        headers: &[(HeaderName, String)],
        body: Bytes,
    ) -> Result<Response<Incoming>, SignedAppError> {
        let fail = |e: String| SignedAppError::Fetch {
            url: self.url(path),
            error: e,
        };
        let (send, recv) = self
            .connection
            .open_bi()
            .await
            .map_err(|e| fail(e.to_string()))?;
        let io = TokioIo::new(tokio::io::join(recv, send));
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|e| fail(e.to_string()))?;
        tokio::spawn(async move {
            if let Err(e) = conn.await {
                debug!("share stream: {e}");
            }
        });
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, host_for(self.app))
            .header(header::AUTHORIZATION, self.secret.bearer());
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let request = request
            .body(Full::new(body))
            .map_err(|e| fail(e.to_string()))?;
        let response = sender
            .send_request(request)
            .await
            .map_err(|e| fail(e.to_string()))?;
        if response.status() == StatusCode::FORBIDDEN {
            return Err(SignedAppError::SecretRefused {
                from: host_for(self.app),
            });
        }
        Ok(response)
    }

    /// GETs `path` (`/` first, as in the manifest) with `headers`: an
    /// error for an answer the install secret didn't open
    /// ([`SignedAppError::SecretRefused`]).
    pub async fn get(
        &self,
        path: &str,
        headers: &[(HeaderName, String)],
    ) -> Result<Response<Incoming>, SignedAppError> {
        let encoded: String = path
            .split('/')
            .map(|s| percent_encoding::utf8_percent_encode(s, SEGMENT).to_string())
            .collect::<Vec<_>>()
            .join("/");
        self.send(Method::GET, &encoded, headers, Bytes::new())
            .await
    }

    /// The app's manifest, verified to be signed by its key.
    pub async fn manifest(&self) -> Result<SignedManifest, SignedAppError> {
        let (manifest, _) = self.manifest_unless(None).await?;
        Ok(manifest.expect("no ETag sent"))
    }

    /// The app's manifest, verified, and its `ETag`; with `etag` (the last
    /// one's), `None` if it is unchanged since (a `304`).
    pub async fn manifest_unless(
        &self,
        etag: Option<&str>,
    ) -> Result<(Option<SignedManifest>, Option<String>), SignedAppError> {
        let path = format!("/{MANIFEST_FILE}");
        let headers: Vec<_> = etag
            .map(|e| (header::IF_NONE_MATCH, e.to_owned()))
            .into_iter()
            .collect();
        let response = self.get(&path, &headers).await?;
        let fresh = response
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        if etag.is_some() && response.status() == StatusCode::NOT_MODIFIED {
            return Ok((None, fresh.or(etag.map(str::to_owned))));
        }
        let body = self.read(&path, response, MAX_MANIFEST_LEN as u64).await?;
        let manifest = SignedManifest::verify(&body, Some(self.app)).map_err(|error| {
            SignedAppError::Manifest {
                from: self.url(&path),
                error,
            }
        })?;
        Ok((Some(manifest), fresh))
    }

    /// GETs the file at `path` and hands its body to `sink`, failing
    /// beyond `limit` bytes.
    pub async fn file(
        &self,
        path: &str,
        limit: u64,
        mut sink: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<(), SignedAppError> {
        let response = self.get(path, &[]).await?;
        self.check(path, &response, limit)?;
        let mut body = response.into_body();
        let mut len = 0u64;
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| SignedAppError::Fetch {
                url: self.url(path),
                error: e.to_string(),
            })?;
            let Ok(chunk) = frame.into_data() else {
                continue;
            };
            len += chunk.len() as u64;
            if len > limit {
                return Err(SignedAppError::TooLarge {
                    path: path.to_owned(),
                });
            }
            sink(&chunk)?;
        }
        Ok(())
    }

    /// Tells the computer this device has `version` now (installed, or
    /// staged).
    pub async fn done(&self, version: u64) -> Result<(), SignedAppError> {
        let body = serde_json::to_vec(&Done { version }).expect("serializes");
        let content_type = [(header::CONTENT_TYPE, "application/json".to_owned())];
        let response = self
            .send(Method::POST, DONE_PATH, &content_type, body.into())
            .await?;
        if !response.status().is_success() {
            return Err(SignedAppError::Fetch {
                url: self.url(DONE_PATH),
                error: response.status().to_string(),
            });
        }
        Ok(())
    }

    /// The body of a `200` for `path`, at most `limit` bytes.
    pub async fn read(
        &self,
        path: &str,
        response: Response<Incoming>,
        limit: u64,
    ) -> Result<Bytes, SignedAppError> {
        self.check(path, &response, limit)?;
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        match Limited::new(response.into_body(), limit).collect().await {
            Ok(body) => Ok(body.to_bytes()),
            Err(e) if e.is::<http_body_util::LengthLimitError>() => Err(SignedAppError::TooLarge {
                path: path.to_owned(),
            }),
            Err(e) => Err(SignedAppError::Fetch {
                url: self.url(path),
                error: e.to_string(),
            }),
        }
    }

    /// An error unless `response` is a `200` whose length (if it says)
    /// is at most `limit`.
    fn check(
        &self,
        path: &str,
        response: &Response<Incoming>,
        limit: u64,
    ) -> Result<(), SignedAppError> {
        if response.status() != StatusCode::OK {
            return Err(SignedAppError::Fetch {
                url: self.url(path),
                error: response.status().to_string(),
            });
        }
        let length = response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v: &HeaderValue| v.to_str().ok()?.parse::<u64>().ok());
        if length.is_some_and(|n| n > limit) {
            return Err(SignedAppError::TooLarge {
                path: path.to_owned(),
            });
        }
        Ok(())
    }

    /// The endpoint it connected from.
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// How errors name `path` at this source.
    fn url(&self, path: &str) -> String {
        format!("{}{path} (shared)", host_for(self.app))
    }
}

fn unreachable(app: PublicKey, error: String) -> SignedAppError {
    SignedAppError::Fetch {
        url: format!("{} (shared)", host_for(app)),
        error,
    }
}

/// What a path segment percent-encodes: as the URL spec's path segment
/// set, plus `%`, so a file name is never read as an escape.
const SEGMENT: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'%');
