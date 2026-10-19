//! Invites and the links that carry them.

use std::fmt;
use std::time::Duration;

use anyhow::Context;
use iroh::{Endpoint, EndpointAddr, Watcher};
use kith_proto::{AddLink, InviteToken};
use tokio::time::timeout;
use tracing::warn;

use crate::KithServer;
#[cfg(feature = "qr")]
use crate::qr::{QrStyle, render_qr};
use crate::store::{InviteRecord, Store, now};

/// How long [`KithServer::invite`] waits for the endpoint to be reachable
/// through a relay. Connecting to one normally takes a second or two; this
/// leaves room for a slow first net report (iroh allows it 10 s) and a
/// retry of the relay connection.
pub const REACHABLE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long an invite is valid unless [`InviteOptions::expires_in`] says
/// otherwise: time enough to get it to a phone, and invites nobody used
/// don't stay valid forever.
pub const DEFAULT_INVITE_EXPIRY: Duration = Duration::from_secs(24 * 60 * 60);

/// What an add link carries besides the endpoint id.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LinkStyle {
    /// The relay URL only (the default). The phone reaches the server
    /// through its relay and moves to a direct path from there (iroh
    /// exchanges addresses and hole-punches), so adding the app needs
    /// internet. The QR code stays small, and a link that is shared or
    /// screenshotted doesn't reveal the server's LAN, VPN or IPv6
    /// addresses.
    #[default]
    Short,
    /// The relay URL plus the endpoint's direct addresses, so a phone on
    /// the same network can add the app without internet. Bigger, and
    /// reveals those addresses to whoever sees the link.
    Full,
}

/// Options for [`create_invite`] and [`KithServer::invite`].
#[derive(Debug, Clone)]
pub struct InviteOptions {
    /// Copied to the phones that redeem it, e.g. "Anna's phone".
    pub label: Option<String>,
    /// How long it is valid. Default [`DEFAULT_INVITE_EXPIRY`] (a day);
    /// `None`: never expires.
    pub expires_in: Option<Duration>,
    /// How many phones can redeem it. Default 1.
    pub uses: u32,
    /// What the link carries; only used by [`KithServer::invite`]. Default
    /// [`LinkStyle::Short`].
    pub link: LinkStyle,
}

impl Default for InviteOptions {
    fn default() -> Self {
        Self {
            label: None,
            expires_in: Some(DEFAULT_INVITE_EXPIRY),
            uses: 1,
            link: LinkStyle::Short,
        }
    }
}

/// An invite from [`KithServer::invite`]: the token, and the link that
/// shows it to a phone. `Display` prints the link.
#[derive(Debug, Clone)]
pub struct Invite {
    link: AddLink,
}

impl Invite {
    /// The one-time secret. The store only has its hash.
    pub fn token(&self) -> InviteToken {
        self.link.invite.expect("an invite's link has a token")
    }

    /// The `kith://add` link that adds the app to a phone and pairs it.
    pub fn link(&self) -> &AddLink {
        &self.link
    }

    /// The link as a QR code for a terminal with light text on a dark
    /// background; see [`qr_with`](Self::qr_with).
    #[cfg(feature = "qr")]
    pub fn qr(&self) -> anyhow::Result<String> {
        self.qr_with(QrStyle::Dark)
    }

    /// The link as a QR code; see [`render_qr`](crate::render_qr).
    #[cfg(feature = "qr")]
    pub fn qr_with(&self, style: QrStyle) -> anyhow::Result<String> {
        render_qr(&self.link, style)
    }
}

impl fmt::Display for Invite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.link.fmt(f)
    }
}

impl KithServer {
    /// Creates an invite in the store; see [`create_invite`].
    pub async fn create_invite(&self, options: InviteOptions) -> anyhow::Result<InviteToken> {
        create_invite(self.store(), options).await
    }

    /// Creates an invite and its link, once phones can reach `endpoint`
    /// (the one this server is registered on).
    ///
    /// Waits up to [`REACHABLE_TIMEOUT`] for the endpoint to be connected
    /// to its home relay, since a [`LinkStyle::Short`] link only works
    /// through it. If that doesn't happen, a short link fails with an
    /// error; a [`LinkStyle::Full`] one falls back to the direct addresses
    /// (with a warning), for phones on the same network. The invite is only
    /// stored once its link is ready, so a failure leaves nothing behind.
    ///
    /// For a different wait, use [`create_invite`] and [`invite_link`].
    pub async fn invite(
        &self,
        endpoint: &Endpoint,
        options: InviteOptions,
    ) -> anyhow::Result<Invite> {
        let style = options.link;
        let addr = match reachable_addr(endpoint).await {
            Some(addr) => addr,
            None if style == LinkStyle::Full && endpoint.addr().ip_addrs().next().is_some() => {
                warn!(
                    "no relay after {}s; the link only works where the server's direct addresses are reachable",
                    REACHABLE_TIMEOUT.as_secs()
                );
                endpoint.addr()
            }
            None => anyhow::bail!(
                "the endpoint isn't connected to a relay after {}s, so phones couldn't reach it (is it online?)",
                REACHABLE_TIMEOUT.as_secs()
            ),
        };
        let token = self.create_invite(options).await?;
        Ok(Invite {
            link: invite_link(addr, token, style),
        })
    }
}

/// The endpoint's address once it is connected to a relay and has its
/// relay URL, or `None` after [`REACHABLE_TIMEOUT`].
async fn reachable_addr(endpoint: &Endpoint) -> Option<EndpointAddr> {
    let wait = async {
        endpoint.online().await;
        let mut watcher = endpoint.watch_addr();
        loop {
            let addr = watcher.get();
            if addr.relay_urls().next().is_some() {
                return addr;
            }
            if watcher.updated().await.is_err() {
                // The endpoint is gone; the timeout ends this.
                std::future::pending::<()>().await;
            }
        }
    };
    timeout(REACHABLE_TIMEOUT, wait).await.ok()
}

/// Creates an invite in `store` and returns its token, which is not stored
/// anywhere: show it (see [`invite_link`]) and forget it. Works without a
/// running server, e.g. from a CLI sharing a [`FileStore`](crate::FileStore).
///
/// [`InviteOptions::link`] doesn't apply here.
pub async fn create_invite(
    store: &dyn Store,
    options: InviteOptions,
) -> anyhow::Result<InviteToken> {
    anyhow::ensure!(options.uses > 0, "an invite needs at least one use");
    let token = InviteToken::generate();
    let created_at = now();
    let expires_at = options
        .expires_in
        .map(|d| created_at.saturating_add(d.as_secs()));
    store
        .create_invite(InviteRecord {
            token_hash: token.hash(),
            label: options.label,
            created_at,
            expires_at,
            uses_left: options.uses,
            used_up_at: None,
        })
        .await
        .context("storing invite")?;
    Ok(token)
}

/// The link that adds the server at `addr` to a phone and pairs it with
/// `token`. `style` decides which of `addr`'s addresses go in; the server
/// should be reachable through the relay in `addr` (see
/// [`KithServer::invite`], which waits for that).
pub fn invite_link(addr: impl Into<EndpointAddr>, token: InviteToken, style: LinkStyle) -> AddLink {
    let mut addr = addr.into();
    if style == LinkStyle::Short {
        addr.addrs.retain(|a| a.is_relay());
    }
    AddLink::new(addr, Some(token))
}

#[cfg(test)]
mod tests {
    use iroh::{RelayUrl, SecretKey};

    use super::*;

    fn addr() -> EndpointAddr {
        let relay: RelayUrl = "https://euc1-1.relay.n0.iroh-canary.iroh.link./"
            .parse()
            .unwrap();
        EndpointAddr::new(SecretKey::generate().public())
            .with_relay_url(relay)
            .with_ip_addr("192.168.1.20:51234".parse().unwrap())
            .with_ip_addr("100.101.102.103:51234".parse().unwrap())
            .with_ip_addr("[2001:db8::1]:51235".parse().unwrap())
    }

    #[test]
    fn short_links_carry_only_id_and_relay() {
        let addr = addr();
        let token = InviteToken::generate();
        let short = invite_link(addr.clone(), token, LinkStyle::Short);
        assert_eq!(short.addr().id, addr.id);
        assert_eq!(
            short.addr().relay_urls().collect::<Vec<_>>(),
            addr.relay_urls().collect::<Vec<_>>()
        );
        assert_eq!(short.addr().ip_addrs().count(), 0);
        assert_eq!(short.invite, Some(token));

        let full = invite_link(addr.clone(), token, LinkStyle::Full);
        assert_eq!(full.addr(), &addr);
        assert!(short.to_string().len() < full.to_string().len());

        // What the phone parses is what was built.
        let parsed: AddLink = short.to_string().parse().unwrap();
        assert_eq!(parsed, short);
    }

    #[test]
    fn invite_displays_its_link() {
        let token = InviteToken::generate();
        let invite = Invite {
            link: invite_link(addr(), token, LinkStyle::Short),
        };
        assert_eq!(invite.token(), token);
        assert_eq!(invite.to_string(), invite.link().to_string());
        assert!(invite.to_string().ends_with(&format!("&invite={token}")));
    }
}
