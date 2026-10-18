//! Server side of Kith's paired mode: the SDK an app embeds.
//!
//! - Plugs into the app's own iroh endpoint as two protocol handlers (see
//!   [`KithServer::register`]), so the node can run other protocols too.
//! - Phones pair by redeeming an invite ([`KithServer::create_invite`],
//!   [`invite_link`]) and are kept on an allowed list in a [`Store`]
//!   ([`FileStore`] by default, [`MemoryStore`] for tests, or the app's
//!   own). [`Hooks`] let the app approve phones itself.
//! - Each browser connection arrives as a [`KithStream`] with the phone's
//!   verified identity ([`ClientInfo`]), from a [`KithListener`]: serve it
//!   with axum directly (feature `axum`, on by default) or forward it to a
//!   local TCP port with [`proxy_to_tcp`].
//!
//! The server's identity is its key: see [`load_or_create_secret_key`].

#[cfg(feature = "axum")]
mod axum;
mod file_store;
mod key;
mod proxy;
#[cfg(feature = "qr")]
mod qr;
mod server;
mod store;
mod stream;

pub use file_store::FileStore;
pub use key::load_or_create_secret_key;
pub use proxy::proxy_to_tcp;
#[cfg(feature = "qr")]
pub use qr::render_qr;
pub use server::{
    Hooks, InviteOptions, KithProtocol, KithServer, PairProtocol, create_invite, invite_link,
};
pub use store::{ClientRecord, InviteRecord, MemoryStore, Store, UnixTime};
pub use stream::{ClientInfo, KithListener, KithStream};

// Re-exported so apps use the exact versions this crate was built with.
pub use iroh;
pub use kith_proto;
pub use kith_proto::{AddLink, InviteToken, PairError};
