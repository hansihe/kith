//! Server side of Kith's paired mode: the SDK an app embeds.
//!
//! - Plugs into the app's own iroh endpoint as two protocol handlers (see
//!   [`KithServer::register`]), so the node can run other protocols too.
//! - Phones pair by redeeming an invite ([`KithServer::invite`], which
//!   waits until phones can reach the endpoint and returns the
//!   `kith://add` link, or [`create_invite`] and [`invite_link`] without a
//!   running server) and are kept on an allowed list in a [`Store`]
//!   ([`FileStore`] by default, [`MemoryStore`] for tests, or the app's
//!   own). [`Hooks`] let the app approve phones itself.
//! - Each browser connection arrives as a [`KithStream`] with the phone's
//!   verified identity ([`ClientInfo`]), from a [`KithListener`]: serve it
//!   with axum directly (feature `axum`, on by default) or forward it to a
//!   local TCP port with [`proxy_to_tcp`].
//! - The server can also expose other TCP servers (a dev server's port),
//!   each at a host of its own, `<label>-<server id>.alt`, for the app's
//!   pages: [`KithServer::expose`].
//! - [`cross_site_guard`] (feature `axum`) refuses requests that other
//!   sites' pages made with the phone's identity, such as those of a page
//!   the app shows in a frame.
//! - Feature `qr`: invite links as terminal QR codes (`Invite::qr`,
//!   `render_qr`).
//! - Feature `share`: a signed app's files for holders of its install
//!   secret, over iroh (`ShareServer`, what `kith share` runs).
//!
//! The server's identity is its key: see [`load_or_create_secret_key`].
//!
//! # Examples
//!
//! In this crate's `examples/` directory. Both need the `qr` feature and
//! keep their state in a directory given as an argument; they print an
//! invite QR code and serve until ctrl-c.
//!
//! - `axum.rs`: an axum app that greets each phone by its id.
//!   `cargo run -p kith-server --features qr --example axum -- ./state`
//! - `proxy.rs`: an existing local web app behind Kith (what `kith
//!   serve` does).
//!   `cargo run -p kith-server --features qr --example proxy -- 127.0.0.1:3000 ./state`

#[cfg(feature = "axum")]
mod axum;
mod file_store;
#[cfg(feature = "axum")]
pub mod guard;
mod invite;
mod key;
mod proxy;
#[cfg(feature = "qr")]
mod qr;
mod server;
#[cfg(feature = "share")]
mod share;
mod store;
mod stream;

pub use file_store::FileStore;
#[cfg(feature = "axum")]
pub use guard::{cross_site_guard, cross_site_refusal};
pub use invite::{
    DEFAULT_INVITE_EXPIRY, Invite, InviteOptions, LinkStyle, REACHABLE_TIMEOUT, create_invite,
    invite_link,
};
pub use key::{load_or_create_secret_key, save_new_secret_key};
pub use proxy::proxy_to_tcp;
#[cfg(feature = "qr")]
pub use qr::{QrStyle, render_qr};
pub use server::{ExposeTarget, Hooks, KithProtocol, KithServer, PairProtocol};
#[cfg(feature = "share")]
pub use share::{ShareEvent, ShareProtocol, ShareServer};
pub use store::{ClientRecord, InviteRecord, MemoryStore, SPENT_INVITE_RETENTION, Store, UnixTime};
pub use stream::{ClientInfo, KithListener, KithStream};

// Re-exported so apps use the exact versions this crate was built with.
pub use iroh;
pub use kith_proto;
pub use kith_proto::{AddLink, ExposedLabel, InstallSecret, InviteToken, PairError};
