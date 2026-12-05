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

use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tracing::{debug, error};

use crate::ClientInfo;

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
    if let Some(why) = cross_site_refusal(req.headers(), client) {
        debug!(client = %client.id.fmt_short(), method = %req.method(), uri = %req.uri(), "refused: {why}");
        return (StatusCode::FORBIDDEN, "Not from this app's pages.\n").into_response();
    }
    next.run(req).await
}

/// Why [`cross_site_guard`] refuses a request with these headers from
/// `client`, or `None` if it lets it through. For servers that don't use
/// axum's middleware.
pub fn cross_site_refusal(headers: &HeaderMap, client: &ClientInfo) -> Option<String> {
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
}
