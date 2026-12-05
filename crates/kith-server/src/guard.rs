//! Refusing requests that other sites' pages made with the phone's
//! identity.
//!
//! The phone's identity ([`ClientInfo`]) comes with every request to the
//! app, like a cookie, whoever made it. In the Kith app that can be a page
//! the app's own window shows in a frame: what the server exposes
//! ([`KithServer::expose`](crate::KithServer::expose)) at another site, or
//! any other site. Its requests to the app have the app as their top-level
//! site, so the phone's checks that keep apps apart let them through.
//!
//! [`cross_site_guard`] refuses them by what the browser says about each
//! request, which a page can't change:
//!
//! - To the app's own origin (`https://<server id>.alt`):
//!   `Sec-Fetch-Site` must be `same-origin` or `none` (the user opened the
//!   page), or absent (not a browser, such as `curl` through `kith socks`).
//!   The browser sends it with every request, also those that carry no
//!   `Origin`: images, frames, no-cors fetches, WebSocket handshakes.
//! - To a backend (`https://<server id>.<app id>.alt`, with
//!   [`ClientInfo::from`]): `Origin`, if there is one, must be the app's,
//!   `https://<from>.alt`. Not `Sec-Fetch-Site`: WebKit calls the app's own
//!   requests to its backends `cross-site`, since it takes every `.alt` host
//!   for its own site. Requests without an `Origin` (an image, say) pass:
//!   their page can't read the answer, so a backend shouldn't change
//!   anything on a `GET`.
//! - To a host the server exposes and serves itself
//!   (`https://<label>-<server id>.alt`, with [`ClientInfo::exposed`]):
//!   `Origin`, if there is one, must be that host's own or the app's,
//!   which frames it and may call it. As for backends, requests without an
//!   `Origin` pass: among them the app's frame loading the page. The
//!   app's id comes from the request's host, which a page can't change
//!   either; a host that isn't `<label>-<app>.alt` for this label lets no
//!   `Origin` in.

use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tracing::{debug, error};

use crate::{ClientInfo, ExposedLabel};

/// Middleware that answers `403 Forbidden` to requests other sites' pages
/// made (see [the module](self)), for
/// [`axum::middleware::from_fn`]. Needs [`ClientInfo`] as connect info
/// (`into_make_service_with_connect_info::<ClientInfo>()`); without it,
/// every request gets `500`.
///
/// ```no_run
/// # async fn run(server: kith_server::KithServer, app: axum::Router) {
/// use kith_server::{ClientInfo, cross_site_guard};
///
/// let app = app.layer(axum::middleware::from_fn(cross_site_guard));
/// axum::serve(
///     server.listener().expect("taken once"),
///     app.into_make_service_with_connect_info::<ClientInfo>(),
/// )
/// .await
/// .unwrap();
/// # }
/// ```
pub async fn cross_site_guard(req: Request, next: Next) -> Response {
    let Some(ConnectInfo(client)) = req.extensions().get::<ConnectInfo<ClientInfo>>() else {
        error!(
            "cross_site_guard needs ClientInfo as connect info: serve with \
             into_make_service_with_connect_info::<ClientInfo>()"
        );
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    // HTTP/2 has the host in the URI, HTTP/1.1 in `Host`.
    let host = req
        .uri()
        .host()
        .or_else(|| req.headers().get(header::HOST)?.to_str().ok());
    if let Some(why) = refusal(req.headers(), host, client) {
        debug!(client = %client.id.fmt_short(), method = %req.method(), uri = %req.uri(), "refused: {why}");
        return (StatusCode::FORBIDDEN, "Not from this app's pages.\n").into_response();
    }
    next.run(req).await
}

/// Why [`cross_site_guard`] refuses a request with these headers from
/// `client`, or `None` if it lets it through. For servers that don't use
/// axum's middleware. The host is the `Host` header's: with HTTP/2, add
/// the URI's as `Host`.
pub fn cross_site_refusal(headers: &HeaderMap, client: &ClientInfo) -> Option<String> {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    refusal(headers, host, client)
}

fn refusal(headers: &HeaderMap, host: Option<&str>, client: &ClientInfo) -> Option<String> {
    if let Some(label) = &client.exposed {
        let origin = headers.get(header::ORIGIN)?;
        let app = host
            .and_then(|h| ExposedLabel::from_host(&normalize_host(h)))
            .filter(|(_, l)| l == label)
            .map(|(app, _)| app);
        let allowed = app.is_some_and(|app| {
            let origin = origin.as_bytes();
            origin == format!("https://{}", label.host(app)).as_bytes()
                || origin == format!("https://{}.alt", app.to_z32()).as_bytes()
        });
        return (!allowed).then(|| {
            format!(
                "Origin {} isn't {label}'s or its app's (host {host:?})",
                String::from_utf8_lossy(origin.as_bytes())
            )
        });
    }
    match client.from {
        None => match headers.get("sec-fetch-site").map(|v| v.as_bytes()) {
            None | Some(b"same-origin" | b"none") => None,
            Some(site) => Some(format!("Sec-Fetch-Site: {}", String::from_utf8_lossy(site))),
        },
        Some(app) => {
            let origin = headers.get(header::ORIGIN)?;
            let expected = format!("https://{}.alt", app.to_z32());
            (origin.as_bytes() != expected.as_bytes()).then(|| {
                format!(
                    "Origin {} isn't the app's",
                    String::from_utf8_lossy(origin.as_bytes())
                )
            })
        }
    }
}

/// Lowercase, without port or trailing dot.
fn normalize_host(host: &str) -> String {
    let host = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    };
    host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;
    use iroh::SecretKey;

    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (name, value) in pairs {
            h.insert(*name, HeaderValue::from_str(value).unwrap());
        }
        h
    }

    #[test]
    fn the_apps_own_origin_takes_same_origin_requests_only() {
        let client = ClientInfo {
            id: SecretKey::generate().public(),
            from: None,
            exposed: None,
        };
        let refused =
            |pairs: &[(&'static str, &str)]| cross_site_refusal(&headers(pairs), &client).is_some();
        assert!(!refused(&[]), "not a browser");
        assert!(!refused(&[("sec-fetch-site", "same-origin")]));
        assert!(!refused(&[("sec-fetch-site", "none")]));
        for site in ["cross-site", "same-site", "Same-Origin", ""] {
            assert!(refused(&[("sec-fetch-site", site)]), "{site:?}");
        }
        // What decides is Sec-Fetch-Site, not Origin.
        assert!(refused(&[
            ("sec-fetch-site", "cross-site"),
            ("origin", "https://x.alt"),
        ]));
    }

    #[test]
    fn a_backend_takes_its_apps_origin_only() {
        let app = SecretKey::generate().public();
        let client = ClientInfo {
            id: SecretKey::generate().public(),
            from: Some(app),
            exposed: None,
        };
        let refused =
            |pairs: &[(&'static str, &str)]| cross_site_refusal(&headers(pairs), &client).is_some();
        let own = format!("https://{}.alt", app.to_z32());
        assert!(!refused(&[]));
        // WebKit's word for the app's own requests to its backends.
        assert!(!refused(&[
            ("origin", &own),
            ("sec-fetch-site", "cross-site")
        ]));
        assert!(!refused(&[
            ("origin", &own),
            ("sec-fetch-site", "same-site")
        ]));
        assert!(!refused(&[("sec-fetch-site", "cross-site")]), "no Origin");
        let exposed = format!("https://dev-{}.alt", app.to_z32());
        for origin in [
            exposed.as_str(),
            "https://example.com",
            "null",
            &own.to_uppercase(),
        ] {
            assert!(refused(&[("origin", origin)]), "{origin}");
        }
    }

    #[test]
    fn an_exposed_host_takes_its_own_origin_and_its_apps() {
        let app = SecretKey::generate().public();
        let dev: ExposedLabel = "dev".parse().unwrap();
        let client = ClientInfo {
            id: SecretKey::generate().public(),
            from: None,
            exposed: Some(dev.clone()),
        };
        let host = dev.host(app);
        let refused = |host: Option<&str>, pairs: &[(&'static str, &str)]| {
            refusal(&headers(pairs), host, &client).is_some()
        };
        let own = format!("https://{host}");
        let apps = format!("https://{}.alt", app.to_z32());
        let h = Some(host.as_str());

        assert!(!refused(h, &[]), "not a browser");
        // The app's frame loading it: cross-site, no Origin.
        assert!(!refused(h, &[("sec-fetch-site", "cross-site")]));
        assert!(!refused(
            h,
            &[("origin", &own), ("sec-fetch-site", "same-origin")]
        ));
        assert!(!refused(
            h,
            &[("origin", &apps), ("sec-fetch-site", "cross-site")]
        ));
        // Hosts as browsers send them.
        let upper = format!("{}:443", host.to_uppercase());
        assert!(!refused(Some(&upper), &[("origin", &own)]));
        assert!(!refused(Some(&format!("{host}.")), &[("origin", &own)]));

        let other_app = format!("https://{}.alt", SecretKey::generate().public().to_z32());
        let sibling = format!("https://web-{}.alt", app.to_z32());
        let backend = format!(
            "https://{}.{}.alt",
            SecretKey::generate().public().to_z32(),
            app.to_z32()
        );
        for origin in [
            other_app.as_str(),
            &sibling,
            &backend,
            "null",
            "https://example.com",
            &own.to_uppercase(),
        ] {
            assert!(refused(h, &[("origin", origin)]), "{origin}");
        }
        // A host that isn't this label's lets no Origin in.
        let web = format!("web-{}.alt", app.to_z32());
        for host in [None, Some("example.com"), Some(web.as_str())] {
            assert!(refused(host, &[("origin", &own)]), "{host:?}");
            assert!(!refused(host, &[]), "{host:?}, no Origin");
        }
    }
}
