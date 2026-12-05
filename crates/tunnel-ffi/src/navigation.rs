//! What an app window does with a load: the rules every platform's window
//! follows, from the URL alone. The window shows its app's origin
//! (`https://<id>.alt`) and nothing else; frames may show other sites, but
//! never another app or a backend.

use tunnel_core::host_for;
use tunnel_core::kith_proto::ExposedLabel;
use url::Url;

/// Where a top-level load in an app's window goes, see [`navigation`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum Navigation {
    /// The app's own origin: load it in the window.
    Same,
    /// `about:`, `data:` or `blob:`: the engine loads it in the window
    /// (and refuses what it refuses), as it isn't another place.
    Inline,
    /// Nothing happens. `why` is for logs.
    Drop { why: String },
    /// Another app (`https://<id>.alt`): its window, or the sheet to add it.
    App { host: String },
    /// Handed to the system: the browser, or the app for `scheme`.
    Out {
        scheme: String,
        host: Option<String>,
    },
}

/// Schemes never handed to other apps: they name this app's own files and
/// content (`file:`, `content:`), would let a page pick the receiving
/// component (`intent:`, `android-app:`), or only mean something inside a
/// browser.
const LOCAL_SCHEMES: &[&str] = &[
    "file",
    "content",
    "intent",
    "android-app",
    "android.resource",
    "javascript",
    "vbscript",
    "data",
    "blob",
    "about",
    "view-source",
    "jar",
    "resource",
    "chrome",
    "moz-extension",
];

/// Where a top-level load of `url` in `app_host`'s window goes:
/// - the app's own origin (https, default port) stays: [`Navigation::Same`];
/// - `about:`, `data:` and `blob:` too: [`Navigation::Inline`];
/// - an app's backend (`<backend>.<app>.alt`) is never a page, and what an
///   app's server exposes (`<label>-<app>.alt`) never one of its own:
///   dropped;
/// - `.alt` hosts are only reachable through the tunnel, as `https`: other
///   schemes are never handed to another browser;
/// - `https://<id>.alt` is another app (or this one on another port);
/// - local schemes, and what isn't a URL, are dropped;
/// - anything else goes out.
#[uniffi::export]
pub fn navigation(app_host: String, url: String) -> Navigation {
    let Ok(url) = Url::parse(&url) else {
        return Navigation::Drop {
            why: "not a URL".into(),
        };
    };
    let scheme = url.scheme();
    let host = url_host(&url);
    if scheme == "https"
        && host.as_deref() == Some(&*normal_host(&app_host))
        && url.port().is_none()
    {
        return Navigation::Same;
    }
    if matches!(scheme, "about" | "data" | "blob") {
        return Navigation::Inline;
    }
    leave(scheme, host)
}

/// Whether a frame in `app_host`'s window may load `url`: anything but
/// another app's pages, a backend, or what another app's server exposes.
/// The other app's server would take this window's requests for its own
/// user's. What this app's server exposes (`<label>-<app>.alt`) is shown
/// only in frames: the shell keeps its requests from reaching the app
/// (docs/design.md, "Framing").
#[uniffi::export]
pub fn frame_allowed(app_host: String, url: String) -> bool {
    let Ok(url) = Url::parse(&url) else {
        return true;
    };
    match url_host(&url) {
        Some(host) if host.ends_with(".alt") => {
            let app_host = normal_host(&app_host);
            host == app_host || app_of_exposed(&host).is_some_and(|app| app == app_host)
        }
        _ => true,
    }
}

/// For `<label>-<app id>.alt`, what an app's server exposes: the app's
/// host. `None` for any other host.
#[uniffi::export]
pub fn exposed_app(host: String) -> Option<String> {
    app_of_exposed(&host)
}

fn app_of_exposed(host: &str) -> Option<String> {
    let (app, _) = ExposedLabel::from_host(&normal_host(host))?;
    Some(host_for(app))
}

/// A load off the app's origin.
fn leave(scheme: &str, host: Option<String>) -> Navigation {
    if let Some(host) = host.clone().filter(|h| h.ends_with(".alt")) {
        return if app_of_exposed(&host).is_some() {
            Navigation::Drop {
                why: "an exposed host, only ever in a frame".into(),
            }
        } else if host.matches('.').count() > 1 {
            Navigation::Drop {
                why: "a backend".into(),
            }
        } else if scheme != "https" {
            Navigation::Drop {
                why: format!("an .alt host over {scheme}"),
            }
        } else {
            Navigation::App { host }
        };
    }
    if LOCAL_SCHEMES.contains(&scheme) {
        return Navigation::Drop {
            why: "a local scheme".into(),
        };
    }
    Navigation::Out {
        scheme: scheme.into(),
        host,
    }
}

/// `url`'s host, lower case, without a trailing dot; `None` if it has none.
fn url_host(url: &Url) -> Option<String> {
    url.host_str().filter(|h| !h.is_empty()).map(normal_host)
}

fn normal_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &str = "ph7se93cagiidtcynzkthopnbndxrx8zmkfced4hed5wiurafsio.alt";
    const OTHER: &str = "dwyjcywhqdpgcjynghksbmgwdxreo8uxjx3jd3kwsi4sxpoiya7o.alt";

    fn nav(url: &str) -> Navigation {
        navigation(APP.into(), url.into())
    }

    fn dropped(url: &str) -> bool {
        matches!(nav(url), Navigation::Drop { .. })
    }

    #[test]
    fn the_apps_own_origin_stays() {
        assert_eq!(nav(&format!("https://{APP}/a?b#c")), Navigation::Same);
        assert_eq!(
            nav(&format!("HTTPS://{}./", APP.to_uppercase())),
            Navigation::Same
        );
        assert_eq!(nav(&format!("https://{APP}:443/")), Navigation::Same);
        for inline in ["about:blank", "data:text/html,x", "blob:https://x.alt/1"] {
            assert_eq!(nav(inline), Navigation::Inline, "{inline}");
        }
        // Another port is another origin: it opens the app's window again.
        assert_eq!(
            nav(&format!("https://{APP}:8443/")),
            Navigation::App { host: APP.into() }
        );
    }

    #[test]
    fn other_apps_open_their_window() {
        let other = Navigation::App { host: OTHER.into() };
        assert_eq!(nav(&format!("https://{OTHER}/x")), other);
        assert_eq!(nav(&format!("HTTPS://{}./", OTHER.to_uppercase())), other);
    }

    #[test]
    fn backends_and_non_https_alt_urls_are_dropped() {
        assert!(dropped(&format!(
            "https://5a776caca08fd144bc336f9edaaabcb9.{APP}/"
        )));
        for scheme in ["http", "wss", "ftp", "intent"] {
            assert!(dropped(&format!("{scheme}://{OTHER}/")), "{scheme}");
            assert!(dropped(&format!("{scheme}://{APP}/")), "{scheme}");
        }
    }

    #[test]
    fn local_schemes_and_non_urls_are_dropped() {
        for scheme in LOCAL_SCHEMES
            .iter()
            .filter(|s| !matches!(**s, "about" | "data" | "blob"))
        {
            assert!(dropped(&format!("{scheme}:x")), "{scheme}");
            assert!(
                dropped(&format!("{}://x/y", scheme.to_uppercase())),
                "{scheme}"
            );
        }
        assert!(dropped("intent://scan/#Intent;scheme=zxing;end"));
        for junk in ["", "example.com", "//example.com/", "not a url"] {
            assert!(dropped(junk), "{junk:?}");
        }
    }

    #[test]
    fn everything_else_goes_out() {
        let out = |scheme: &str, host: Option<&str>| Navigation::Out {
            scheme: scheme.into(),
            host: host.map(Into::into),
        };
        assert_eq!(
            nav("https://Example.com/x"),
            out("https", Some("example.com"))
        );
        assert_eq!(nav("http://example.com"), out("http", Some("example.com")));
        assert_eq!(nav("mailto:a@example.com"), out("mailto", None));
        assert_eq!(nav("tel:+4712345678"), out("tel", None));
        assert_eq!(nav("kith://add?app=x"), out("kith", Some("add")));
    }

    #[test]
    fn frames_never_show_another_app() {
        let frame = |url: &str| frame_allowed(APP.into(), url.into());
        assert!(frame(&format!("https://{APP}/f")));
        assert!(frame(&format!("https://{}./f", APP.to_uppercase())));
        assert!(frame("https://example.com/embed"));
        assert!(frame("about:blank"));
        assert!(!frame(&format!("https://{OTHER}/")));
        assert!(!frame(&format!(
            "https://5a776caca08fd144bc336f9edaaabcb9.{APP}/"
        )));
        assert!(!frame(&format!("http://{OTHER}/")));
    }

    #[test]
    fn exposed_hosts_only_in_their_apps_frames() {
        let frame = |url: &str| frame_allowed(APP.into(), url.into());
        assert!(frame(&format!("https://dev-{APP}/f")));
        assert!(frame(&format!("https://5173-{}./", APP.to_uppercase())));
        assert!(!frame(&format!("https://dev-{OTHER}/")));
        assert!(!frame(&format!("https://dev-x{APP}/")));
        assert!(!frame(&format!("https://Not_A_Label-{APP}/")));

        // Never a page of their own: not this app's, not another's.
        for url in [
            format!("https://dev-{APP}/"),
            format!("https://dev-{OTHER}/x"),
            format!("HTTPS://DEV-{}./", OTHER.to_uppercase()),
        ] {
            assert!(dropped(&url), "{url}");
        }
        assert_eq!(exposed_app(format!("Dev-{APP}")), Some(APP.into()));
        assert_eq!(exposed_app(APP.into()), None);
    }
}
