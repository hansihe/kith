//! Fetching an app's manifest and icons ourselves: plain HTTP/1.1 over a
//! stream from the tunnel's connector, the same one the browser's requests
//! end up on behind TLS, so no browser, proxy or certificate is involved.
//!
//! Only ever requests the app's own origin: redirects are followed by hand
//! (at most [`MAX_REDIRECTS`], same origin only), and the manifest and icon
//! URLs must be on it too. Anonymous (no cookies), as the spec fetches
//! manifests. Bodies are capped while reading.

use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::header;
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use tracing::{info, warn};
use tunnel_core::Connector;
use url::Url;

use crate::web_manifest::{AppManifest, app_url, find_manifest_link, origin_of};

const MAX_REDIRECTS: usize = 3;
const MAX_HTML: usize = 512 * 1024;
const MAX_MANIFEST: usize = 256 * 1024;
const MAX_ICON: usize = 1024 * 1024;
/// Longest wait for the next piece of a response.
const READ_TIMEOUT: Duration = Duration::from_secs(20);
/// A dial can take 15 s on its own; then up to five requests.
pub const TIMEOUT: Duration = Duration::from_secs(60);

/// A response whose body was read (up to a cap).
struct Fetched {
    status: StatusCode,
    location: Option<String>,
    body: Vec<u8>,
}

/// Why a fetch got nothing, for logs (`result=…`).
#[derive(Debug)]
pub struct Failure(pub String);

impl<E: std::fmt::Display> From<E> for Failure {
    fn from(e: E) -> Self {
        Self(format!("failed ({e})"))
    }
}

/// The manifest `host`'s start page links to; `Ok(None)` if it links none.
/// Logged as `MANIFEST_FETCH host=… result=…`.
pub async fn manifest(connector: &dyn Connector, host: &str) -> Option<AppManifest> {
    let outcome = tokio::time::timeout(TIMEOUT, fetch_manifest(connector, host)).await;
    match outcome {
        Ok(Ok(Some((manifest, url)))) => {
            info!("MANIFEST_FETCH host={host} result=ok url={url}");
            Some(manifest)
        }
        Ok(Ok(None)) => {
            info!("MANIFEST_FETCH host={host} result=no_manifest_link");
            None
        }
        Ok(Err(Failure(why))) => {
            warn!("MANIFEST_FETCH host={host} result={why}");
            None
        }
        Err(_) => {
            warn!("MANIFEST_FETCH host={host} result=timeout");
            None
        }
    }
}

async fn fetch_manifest(
    connector: &dyn Connector,
    host: &str,
) -> Result<Option<(AppManifest, Url)>, Failure> {
    let mut url: Url = format!("{}/", origin_of(host)).parse()?;
    let mut page = None;
    for _ in 0..=MAX_REDIRECTS {
        let response = get(connector, host, &url, What::Page, MAX_HTML, true)
            .await?
            .expect("truncated, never too big");
        if !response.status.is_redirection() {
            page = Some(response);
            break;
        }
        let next = response
            .location
            .and_then(|l| app_url(&l, Some(&url), host))
            .ok_or_else(|| Failure("redirect_off_origin".into()))?;
        url = next.parse()?;
    }
    let page = page.ok_or_else(|| Failure("page_status_redirects".into()))?;
    if !page.status.is_success() {
        return Err(Failure(format!("page_status_{}", page.status.as_u16())));
    }
    let Some(href) = find_manifest_link(&String::from_utf8_lossy(&page.body)) else {
        return Ok(None);
    };
    let manifest_url: Url = app_url(&href, Some(&url), host)
        .ok_or_else(|| Failure("manifest_off_origin".into()))?
        .parse()?;
    let response = get(
        connector,
        host,
        &manifest_url,
        What::Manifest,
        MAX_MANIFEST,
        false,
    )
    .await?
    .ok_or_else(|| Failure("manifest_too_big".into()))?;
    if !response.status.is_success() {
        return Err(Failure(format!(
            "manifest_status_{}",
            response.status.as_u16()
        )));
    }
    let json: serde_json::Value = serde_json::from_slice(&response.body)
        .map_err(|e| Failure(format!("manifest_not_json ({e})")))?;
    if !json.is_object() {
        return Err(Failure("manifest_not_an_object".into()));
    }
    Ok(Some((
        AppManifest::from_raw(&json, &manifest_url, host),
        manifest_url,
    )))
}

/// An icon's bytes (at most [`MAX_ICON`]), or `None`. `src` must be on
/// `host`'s origin; redirects aren't followed.
pub async fn icon(connector: &dyn Connector, host: &str, src: &str) -> Option<Vec<u8>> {
    let url: Url = app_url(src, None, host)?.parse().ok()?;
    let fetch = get(connector, host, &url, What::Icon, MAX_ICON, false);
    let why = match tokio::time::timeout(TIMEOUT, fetch).await {
        Ok(Ok(Some(response))) if response.status.is_success() => return Some(response.body),
        Ok(Ok(Some(response))) => format!("status_{}", response.status.as_u16()),
        Ok(Ok(None)) => "too_big".into(),
        Ok(Err(Failure(why))) => why,
        Err(_) => "timeout".into(),
    };
    warn!("ICON_FETCH host={host} result={why} src={url}");
    None
}

/// What a request is for, which its headers say.
#[derive(Debug, Clone, Copy)]
enum What {
    /// The app's page, for its manifest link.
    Page,
    Manifest,
    Icon,
}

impl What {
    /// `Accept`, `Sec-Fetch-Mode` and `Sec-Fetch-Dest`.
    fn headers(self) -> [(&'static str, &'static str); 3] {
        let (accept, mode, dest) = match self {
            // A navigation, so a signed app serves its fallback as it
            // would to the browser, but not a document load: a signed app
            // applies a waiting update on those (`is_page_load`), and no
            // page is being loaded here.
            Self::Page => ("text/html,application/xhtml+xml", "navigate", "empty"),
            Self::Manifest => (
                "application/manifest+json,application/json",
                "cors",
                "manifest",
            ),
            Self::Icon => ("image/png,image/webp,image/*;q=0.8", "no-cors", "image"),
        };
        [
            ("accept", accept),
            ("sec-fetch-mode", mode),
            ("sec-fetch-dest", dest),
        ]
    }
}

/// A GET of `path` on `host`, for `what`.
fn request(host: &str, path: &str, what: What) -> Result<Request<Empty<Bytes>>, Failure> {
    let mut request = Request::get(path).header(header::HOST, host).header(
        header::USER_AGENT,
        concat!("Kith/", env!("CARGO_PKG_VERSION")),
    );
    for (name, value) in what.headers() {
        request = request.header(name, value);
    }
    Ok(request.body(Empty::<Bytes>::new())?)
}

/// GETs `url` over a new stream to `host`, without following redirects.
/// Reads at most `max` bytes of the body: beyond that, keeps what it has
/// if `truncate`, else returns `None`.
async fn get(
    connector: &dyn Connector,
    host: &str,
    url: &Url,
    what: What,
    max: usize,
    truncate: bool,
) -> Result<Option<Fetched>, Failure> {
    let stream = connector.connect(host, 443).await?;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    let connection = tokio::spawn(connection);
    let path = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_owned(),
    };
    let request = request(host, &path, what)?;
    let result = async {
        let response = tokio::time::timeout(READ_TIMEOUT, sender.send_request(request))
            .await
            .map_err(|_| Failure("timeout".into()))??;
        let status = response.status();
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|l| l.to_str().ok())
            .map(str::to_owned);
        let mut body = response.into_body();
        let mut out = Vec::new();
        while let Some(frame) = tokio::time::timeout(READ_TIMEOUT, body.frame())
            .await
            .map_err(|_| Failure("timeout".into()))?
        {
            let Ok(data) = frame?.into_data() else {
                continue;
            };
            let room = max - out.len();
            if data.len() > room {
                if !truncate {
                    return Ok(None);
                }
                out.extend_from_slice(&data[..room]);
                break;
            }
            out.extend_from_slice(&data);
        }
        Ok(Some(Fetched {
            status,
            location,
            body: out,
        }))
    }
    .await;
    connection.abort();
    result
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use http_body_util::Full;
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper::{Response, StatusCode};
    use tunnel_core::{BoxStream, ConnectError};

    use super::*;

    pub(crate) const HOST: &str = "ph7se93cagiidtcynzkthopnbndxrx8zmkfced4hed5wiurafsio.alt";

    /// Status, headers and body.
    type Answer = (u16, Vec<(&'static str, String)>, Vec<u8>);

    /// A connector to an in-process HTTP server answering from `routes`
    /// (by path with query), recording requests.
    #[derive(Default, Clone)]
    pub(crate) struct FakeApp {
        pub routes: Arc<Mutex<HashMap<String, Answer>>>,
        pub requests: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl FakeApp {
        pub fn route(
            &self,
            path: &str,
            status: u16,
            headers: &[(&'static str, &str)],
            body: impl Into<Vec<u8>>,
        ) {
            let headers = headers.iter().map(|(k, v)| (*k, v.to_string())).collect();
            self.routes
                .lock()
                .unwrap()
                .insert(path.into(), (status, headers, body.into()));
        }
    }

    #[async_trait]
    impl Connector for FakeApp {
        async fn connect(&self, host: &str, port: u16) -> Result<BoxStream, ConnectError> {
            assert_eq!(port, 443);
            if host != HOST {
                return Err(ConnectError::UnknownHost(host.into()));
            }
            let (client, server) = tokio::io::duplex(64 * 1024);
            let app = self.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<Incoming>| {
                    let app = app.clone();
                    async move {
                        let path = req.uri().to_string();
                        let host = req.headers()[header::HOST].to_str().unwrap().to_owned();
                        app.requests.lock().unwrap().push((host, path.clone()));
                        let route = app.routes.lock().unwrap().get(&path).cloned();
                        let (status, headers, body) =
                            route.unwrap_or((404, vec![], b"no".to_vec()));
                        let mut response =
                            Response::builder().status(StatusCode::from_u16(status).unwrap());
                        for (k, v) in headers {
                            response = response.header(k, v);
                        }
                        Ok::<_, std::convert::Infallible>(
                            response.body(Full::new(Bytes::from(body))).unwrap(),
                        )
                    }
                });
                hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(server), service)
                    .await
                    .ok();
            });
            Ok(Box::new(client))
        }
    }

    /// A signed app applies a waiting update on a page load: these aren't one.
    #[test]
    fn fetches_are_not_page_loads() {
        for what in [What::Page, What::Manifest, What::Icon] {
            let request = request(HOST, "/", what).unwrap();
            assert!(!tunnel_core::signed::is_page_load(&request), "{what:?}");
        }
    }

    #[tokio::test]
    async fn follows_same_origin_redirects_to_the_manifest() {
        let app = FakeApp::default();
        app.route("/", 302, &[("location", "/app/")], "");
        app.route(
            "/app/",
            200,
            &[],
            r#"<html><link rel="manifest" href="m.json?v=1"></html>"#,
        );
        app.route(
            "/app/m.json?v=1",
            200,
            &[],
            r#"{"name": "Notes", "start_url": "./"}"#,
        );
        let manifest = manifest(&app, HOST).await.unwrap();
        assert_eq!(manifest.name.as_deref(), Some("Notes"));
        assert_eq!(manifest.start_url.unwrap(), format!("https://{HOST}/app/"));
        let requests = app.requests.lock().unwrap().clone();
        assert_eq!(
            requests,
            ["/", "/app/", "/app/m.json?v=1"].map(|p| (HOST.to_owned(), p.to_owned()))
        );
    }

    #[tokio::test]
    async fn stays_on_the_origin() {
        let app = FakeApp::default();
        app.route("/", 302, &[("location", "https://evil.example/")], "");
        assert!(manifest(&app, HOST).await.is_none());

        app.route(
            "/",
            200,
            &[],
            r#"<link rel="manifest" href="https://evil.example/m.json">"#,
        );
        assert!(manifest(&app, HOST).await.is_none());

        // Redirects all the way down.
        app.route("/", 302, &[("location", "/")], "");
        assert!(matches!(
            fetch_manifest(&app, HOST).await,
            Err(Failure(why)) if why == "page_status_redirects"
        ));
        assert_eq!(app.requests.lock().unwrap().len(), 2 + MAX_REDIRECTS + 1);
    }

    #[tokio::test]
    async fn bodies_are_capped() {
        let app = FakeApp::default();
        // The page is cut (the link is early on); the manifest isn't.
        let mut page = br#"<link rel="manifest" href="/m.json">"#.to_vec();
        page.resize(MAX_HTML * 2, b' ');
        app.route("/", 200, &[], page);
        app.route("/m.json", 200, &[], vec![b' '; MAX_MANIFEST + 1]);
        assert!(matches!(
            fetch_manifest(&app, HOST).await,
            Err(Failure(why)) if why == "manifest_too_big"
        ));
        app.route("/m.json", 200, &[], "{}");
        assert_eq!(manifest(&app, HOST).await, Some(AppManifest::default()));

        app.route("/i.png", 200, &[], vec![0; MAX_ICON + 1]);
        assert_eq!(
            icon(&app, HOST, &format!("https://{HOST}/i.png")).await,
            None
        );
        app.route("/i.png", 200, &[], vec![1, 2, 3]);
        assert_eq!(
            icon(&app, HOST, &format!("https://{HOST}/i.png")).await,
            Some(vec![1, 2, 3])
        );
        assert_eq!(icon(&app, HOST, "https://evil.example/i.png").await, None);
    }

    #[tokio::test]
    async fn pages_without_a_manifest() {
        let app = FakeApp::default();
        app.route("/", 200, &[], "<p>hi</p>");
        assert!(matches!(fetch_manifest(&app, HOST).await, Ok(None)));
        app.route("/", 500, &[], "");
        assert!(
            matches!(fetch_manifest(&app, HOST).await, Err(Failure(why)) if why == "page_status_500")
        );
        app.route("/", 200, &[], r#"<link rel="manifest" href="/m.json">"#);
        app.route("/m.json", 200, &[], "[1]");
        assert!(fetch_manifest(&app, HOST).await.is_err());
    }
}
