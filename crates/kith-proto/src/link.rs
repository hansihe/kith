//! The link that adds an app to the phone.

use std::fmt;
use std::str::FromStr;

use iroh::{EndpointAddr, PublicKey};
use iroh_tickets::endpoint::EndpointTicket;
use url::{Host, Url};

use crate::{InstallSecret, InviteToken, LINK_SCHEME, SecretParseError, TokenParseError};

/// `kith://add?ticket=<ticket>[&invite=<token>]`, shown as a QR code or
/// pasted.
///
/// With an invite the phone pairs first; without one it connects directly
/// (and offers both paired and open mode). Parsing also accepts a bare
/// endpoint ticket, so a dumbpipe ticket pastes as-is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddLink {
    /// Endpoint id plus address hints (relay URL, direct addresses).
    pub ticket: EndpointTicket,
    pub invite: Option<InviteToken>,
}

impl AddLink {
    pub fn new(addr: impl Into<EndpointAddr>, invite: Option<InviteToken>) -> Self {
        Self {
            ticket: EndpointTicket::new(addr.into()),
            invite,
        }
    }

    pub fn addr(&self) -> &EndpointAddr {
        self.ticket.endpoint_addr()
    }
}

impl fmt::Display for AddLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Tickets and tokens are lowercase base32, so nothing needs
        // percent-encoding.
        write!(f, "{LINK_SCHEME}://add?ticket={}", self.ticket)?;
        if let Some(invite) = &self.invite {
            write!(f, "&invite={invite}")?;
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LinkParseError {
    #[error("not a {LINK_SCHEME}:// link: {0}")]
    Url(#[from] url::ParseError),
    #[error("unsupported link action {0:?}, expected \"add\"")]
    UnknownAction(String),
    #[error("link has no ticket")]
    MissingTicket,
    /// A signed app's link ([`AppLink`]) where a server's was expected.
    #[error("this link adds a signed app, not a server")]
    AppLink,
    #[error("invalid app key: {0}")]
    AppKey(String),
    #[error("invalid app source: {0}")]
    Source(String),
    #[error("a link has either src or share, not both")]
    TwoSources,
    #[error("invalid ticket: {0}")]
    Ticket(#[from] iroh_tickets::ParseError),
    #[error(transparent)]
    Invite(#[from] TokenParseError),
    #[error(transparent)]
    Share(#[from] SecretParseError),
}

impl FromStr for AddLink {
    type Err = LinkParseError;

    /// Accepts the [`Display`](fmt::Display) form (query parameters in any
    /// order, unknown ones ignored) or a bare endpoint ticket. Surrounding
    /// whitespace is ignored.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        let is_link = s
            .get(..LINK_SCHEME.len() + 1)
            .is_some_and(|p| p.eq_ignore_ascii_case(&format!("{LINK_SCHEME}:")));
        if !is_link {
            return Ok(Self {
                ticket: s.parse()?,
                invite: None,
            });
        }

        let url = add_url(s)?;
        if url.query_pairs().any(|(k, _)| k == "app") {
            return Err(LinkParseError::AppLink);
        }
        let mut ticket = None;
        let mut invite = None;
        for (key, value) in url.query_pairs() {
            match &*key {
                "ticket" => ticket = Some(value.parse()?),
                "invite" => invite = Some(value.parse()?),
                _ => {}
            }
        }
        Ok(Self {
            ticket: ticket.ok_or(LinkParseError::MissingTicket)?,
            invite,
        })
    }
}

fn add_url(s: &str) -> Result<Url, LinkParseError> {
    let url = Url::parse(s)?;
    let action = url.host_str().unwrap_or_default();
    if action != "add" {
        return Err(LinkParseError::UnknownAction(action.to_owned()));
    }
    Ok(url)
}

/// `kith://add?app=<publisher key>&src=<base URL>`: a signed app, served
/// from the files its `kith.manifest` (at `<src>kith.manifest`) lists,
/// signed by the key. The key is the app's id and origin
/// (`https://<key>.alt`); the link is the trust anchor, as a ticket is for
/// a server.
///
/// `kith://add?app=<key>&share=<install secret>` names an app shared from
/// a computer (`kith share`): its source is the endpoint with the app's
/// key, over [`SHARE_ALPN`](crate::SHARE_ALPN), for holders of the
/// secret.
///
/// Without either (`kith://add?app=<key>`), the link names an app
/// installed from a bundle file: it can only be added where that is on
/// the phone already, and has no source to update from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppLink {
    pub publisher: PublicKey,
    /// Where the files are: an `https://` URL ending in `/` (or `http://`
    /// on a loopback host, for testing). No query or fragment.
    pub src: Option<Url>,
    /// The install secret of an app shared from a computer. Never with
    /// [`src`](Self::src).
    pub share: Option<InstallSecret>,
}

impl AppLink {
    /// Checks and normalises `src`: see [`src`](Self::src).
    pub fn new(publisher: PublicKey, src: &str) -> Result<Self, LinkParseError> {
        Ok(Self {
            publisher,
            src: Some(check_src(src)?),
            share: None,
        })
    }

    /// The link of an app shared from a computer, see
    /// [`share`](Self::share).
    pub fn shared(publisher: PublicKey, secret: InstallSecret) -> Self {
        Self {
            publisher,
            src: None,
            share: Some(secret),
        }
    }

    /// The link of an app without a source: one installed from a bundle.
    pub fn local(publisher: PublicKey) -> Self {
        Self {
            publisher,
            src: None,
            share: None,
        }
    }

    /// The URL of `path` (a manifest path, `/` first, decoded) under
    /// [`src`](Self::src); `None` without a source.
    pub fn file_url(&self, path: &str) -> Option<Url> {
        file_url(self.src.as_ref()?, path)
    }
}

/// [`AppLink::file_url`] for a source `src`. `None` only if `src` can't
/// be a base URL, which a checked one always can.
fn file_url(src: &Url, path: &str) -> Option<Url> {
    // Segment by segment, so `?`, `#` and `%` in names are encoded.
    let mut url = src.clone();
    {
        let mut segments = url.path_segments_mut().ok()?;
        segments.pop_if_empty();
        segments.extend(path.trim_start_matches('/').split('/'));
    }
    Some(url)
}

pub(crate) fn check_src(src: &str) -> Result<Url, LinkParseError> {
    let bad = |why: &str| Err(LinkParseError::Source(format!("{src:?}: {why}")));
    let mut url = match Url::parse(src.trim()) {
        Ok(url) => url,
        Err(e) => return bad(&e.to_string()),
    };
    let loopback = match url.host() {
        Some(Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        "http" => return bad("must be https (http only on loopback)"),
        _ => return bad("must be an https URL"),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return bad("no user name or password");
    }
    if url.query().is_some() || url.fragment().is_some() {
        return bad("no query or fragment");
    }
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(url)
}

impl fmt::Display for AppLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{LINK_SCHEME}://add?app={}", self.publisher.to_z32())?;
        if let Some(src) = &self.src {
            let src: String =
                url::form_urlencoded::byte_serialize(src.as_str().as_bytes()).collect();
            write!(f, "&src={src}")?;
        }
        if let Some(secret) = &self.share {
            write!(f, "&share={secret}")?;
        }
        Ok(())
    }
}

impl FromStr for AppLink {
    type Err = LinkParseError;

    /// Accepts the [`Display`](fmt::Display) form, query parameters in any
    /// order, unknown ones ignored. The key may also be hex.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let url = add_url(s.trim())?;
        let mut publisher = None;
        let mut src = None;
        let mut share = None;
        for (key, value) in url.query_pairs() {
            match &*key {
                "app" => {
                    publisher = Some(
                        PublicKey::from_z32(&value)
                            .or_else(|_| value.parse())
                            .map_err(|_| LinkParseError::AppKey(value.clone().into_owned()))?,
                    )
                }
                "src" => src = Some(value.into_owned()),
                "share" => share = Some(value.parse()?),
                _ => {}
            }
        }
        let publisher = publisher.ok_or(LinkParseError::AppKey("missing".into()))?;
        match (src, share) {
            (Some(_), Some(_)) => Err(LinkParseError::TwoSources),
            (Some(src), None) => Self::new(publisher, &src),
            (None, Some(secret)) => Ok(Self::shared(publisher, secret)),
            (None, None) => Ok(Self::local(publisher)),
        }
    }
}

/// Any `kith://add` link: a server's or a signed app's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Link {
    Server(AddLink),
    App(AppLink),
}

impl FromStr for Link {
    type Err = LinkParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.parse::<AddLink>() {
            Ok(link) => Ok(Self::Server(link)),
            Err(LinkParseError::AppLink) => s.parse().map(Self::App),
            Err(e) => Err(e),
        }
    }
}

impl fmt::Display for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Server(link) => link.fmt(f),
            Self::App(link) => link.fmt(f),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use iroh::SecretKey;

    use super::*;

    fn addr() -> EndpointAddr {
        let direct: SocketAddr = "192.0.2.1:4433".parse().unwrap();
        EndpointAddr::new(SecretKey::generate().public()).with_ip_addr(direct)
    }

    #[test]
    fn round_trip_with_and_without_invite() {
        for invite in [Some(InviteToken::generate()), None] {
            let link = AddLink::new(addr(), invite);
            let s = link.to_string();
            assert!(s.starts_with("kith://add?ticket=endpoint"), "{s}");
            assert_eq!(s.contains("&invite="), invite.is_some());
            assert_eq!(s.parse::<AddLink>().unwrap(), link);
        }
    }

    #[test]
    fn params_in_any_order_and_unknown_ignored() {
        let link = AddLink::new(addr(), Some(InviteToken::generate()));
        let s = format!(
            "  KITH://add?v=2&invite={}&ticket={}&x  \n",
            link.invite.unwrap(),
            link.ticket
        );
        assert_eq!(s.parse::<AddLink>().unwrap(), link);
    }

    #[test]
    fn bare_ticket() {
        let link = AddLink::new(addr(), None);
        assert_eq!(link.ticket.to_string().parse::<AddLink>().unwrap(), link);
    }

    #[test]
    fn errors() {
        let ticket = AddLink::new(addr(), None).ticket.to_string();
        let parse = |s: &str| s.parse::<AddLink>().unwrap_err();
        assert!(matches!(
            parse("kith://add?foo=1"),
            LinkParseError::MissingTicket
        ));
        assert!(matches!(
            parse(&format!("kith://remove?ticket={ticket}")),
            LinkParseError::UnknownAction(a) if a == "remove"
        ));
        assert!(matches!(
            parse(&format!("kith://add?ticket={ticket}&invite=nope")),
            LinkParseError::Invite(_)
        ));
        assert!(matches!(
            parse("kith://add?ticket=endpointzz"),
            LinkParseError::Ticket(_)
        ));
        assert!(matches!(
            parse("https://example.com"),
            LinkParseError::Ticket(_)
        ));
    }

    #[test]
    fn app_links() {
        let key = SecretKey::generate().public();
        let link = AppLink::new(key, "https://example.com/notes").unwrap();
        assert_eq!(
            link.src.as_ref().unwrap().as_str(),
            "https://example.com/notes/"
        );
        let s = link.to_string();
        assert_eq!(
            s,
            format!(
                "kith://add?app={}&src=https%3A%2F%2Fexample.com%2Fnotes%2F",
                key.to_z32()
            )
        );
        assert_eq!(s.parse::<AppLink>().unwrap(), link);
        assert_eq!(s.parse::<Link>().unwrap(), Link::App(link.clone()));
        assert!(matches!(s.parse::<AddLink>(), Err(LinkParseError::AppLink)));
        // Hex keys too, unencoded src.
        let hex = format!("kith://add?src=https://example.com/notes/&app={key}");
        assert_eq!(hex.parse::<AppLink>().unwrap(), link);

        assert_eq!(
            link.file_url("/index.html").unwrap().as_str(),
            "https://example.com/notes/index.html"
        );
        assert_eq!(
            link.file_url("/a b/c?#%.js").unwrap().as_str(),
            "https://example.com/notes/a%20b/c%3F%23%25.js"
        );

        // Without a source: installed from a bundle.
        let local = AppLink::local(key);
        assert_eq!(
            local.to_string(),
            format!("kith://add?app={}", key.to_z32())
        );
        assert_eq!(
            local.to_string().parse::<Link>().unwrap(),
            Link::App(local.clone())
        );
        assert_eq!(local.file_url("/index.html"), None);

        let server = AddLink::new(addr(), None);
        assert_eq!(
            server.to_string().parse::<Link>().unwrap(),
            Link::Server(server)
        );

        // Shared from a computer.
        let secret = InstallSecret::generate();
        let shared = AppLink::shared(key, secret);
        assert_eq!(
            shared.to_string(),
            format!("kith://add?app={}&share={secret}", key.to_z32())
        );
        assert_eq!(
            shared.to_string().parse::<Link>().unwrap(),
            Link::App(shared.clone())
        );
        assert_eq!(shared.file_url("/index.html"), None);
        assert!(matches!(
            format!("{shared}&src=https://example.com/").parse::<AppLink>(),
            Err(LinkParseError::TwoSources)
        ));
        assert!(matches!(
            format!("kith://add?app={}&share=nope", key.to_z32()).parse::<AppLink>(),
            Err(LinkParseError::Share(_))
        ));
    }

    #[test]
    fn app_link_sources() {
        let key = SecretKey::generate().public();
        for ok in [
            "https://example.com/",
            "http://127.0.0.1:8080/app/",
            "http://localhost:1/",
            "http://[::1]/",
        ] {
            AppLink::new(key, ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for bad in [
            "http://example.com/",
            "http://10.0.2.2/",
            "ftp://example.com/",
            "file:///sdcard/app/",
            "https://user:pw@example.com/",
            "https://example.com/?v=1",
            "https://example.com/#x",
            "nope",
        ] {
            assert!(
                matches!(AppLink::new(key, bad), Err(LinkParseError::Source(_))),
                "{bad}"
            );
        }
        for bad in [
            "kith://add?app=nope&src=https://example.com/".to_owned(),
            "kith://add?src=https://example.com/".to_owned(),
        ] {
            assert!(bad.parse::<AppLink>().is_err(), "{bad}");
        }
    }
}
