//! The link that adds an app to the phone.

use std::fmt;
use std::str::FromStr;

use iroh::EndpointAddr;
use iroh_tickets::endpoint::EndpointTicket;
use url::Url;

use crate::{InviteToken, LINK_SCHEME, TokenParseError};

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
    #[error("invalid ticket: {0}")]
    Ticket(#[from] iroh_tickets::ParseError),
    #[error(transparent)]
    Invite(#[from] TokenParseError),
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

        let url = Url::parse(s)?;
        let action = url.host_str().unwrap_or_default();
        if action != "add" {
            return Err(LinkParseError::UnknownAction(action.to_owned()));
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
}
