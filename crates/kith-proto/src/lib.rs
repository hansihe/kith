//! Wire format of Kith's paired mode, shared by the server SDK
//! (`kith-server`) and the phone side (`tunnel-core`).
//!
//! Two ALPNs, so one server can offer both next to other iroh protocols:
//!
//! - [`PAIR_ALPN`]: one bi stream. The phone sends a [`PairRequest`] with
//!   its invite token, the server redeems it and answers with a
//!   [`PairResponse`]. Then the phone closes the connection.
//! - [`ALPN`]: normal traffic over one long-lived connection per phone
//!   identity (see [`derive_client_key`], [`derive_backend_key`]). An
//!   allowed phone first receives a [`Welcome`] on a uni stream; a phone that
//!   isn't allowed has the connection closed with [`close_code::NOT_PAIRED`].
//!   Every browser connection is one bi stream that starts with a
//!   [`StreamHeader`], followed by raw bytes in both directions. Streams
//!   for what the server exposes ([`exposed`]) go over the same connection.
//!
//! Control messages are framed by [`write_frame`] / [`read_frame`]: a u16
//! big-endian length, then a JSON object. Unknown fields are ignored so both
//! sides can add fields without a new ALPN.
//!
//! Adding an app is a link, [`AddLink`]: `kith://add?ticket=<ticket>&invite=<token>`.
//! A signed app ([`SignedManifest`]) is added with an [`AppLink`]:
//! `kith://add?app=<publisher key>&src=<https base URL>`, or for one shared
//! from a computer ([`SHARE_ALPN`]) `kith://add?app=<key>&share=<secret>`.

mod client;
pub mod exposed;
mod frame;
mod key;
mod link;
mod manifest;
mod messages;
mod share;
mod token;

pub use client::{
    ConnectError, OpenStreamError, PAIR_TIMEOUT, PairClientError, WELCOME_TIMEOUT, connect,
    open_stream, pair, wait_for_welcome,
};
pub use exposed::{ExposedLabel, LabelParseError, MAX_EXPOSED_LABEL_LEN};
pub use frame::{FrameError, MAX_FRAME_LEN, read_frame, write_frame};
pub use key::{derive_backend_key, derive_client_key};
pub use link::{AddLink, AppLink, Link, LinkParseError};
pub use manifest::{
    FileEntry, MANIFEST_FILE, MANIFEST_TAG, MAX_FILES, MAX_MANIFEST_LEN, Manifest, ManifestError,
    Resolved, SIGNING_CONTEXT, SignedManifest,
};
pub use messages::{PROTOCOL_VERSION, PairError, PairRequest, PairResponse, StreamHeader, Welcome};
pub use share::{DONE_PATH, Done, InstallSecret, SHARE_ALPN, SecretParseError};
pub use token::{InviteToken, TokenParseError};

// Re-exported so both sides use the exact versions this crate was built with.
pub use iroh;
pub use iroh_tickets;

/// ALPN for normal traffic from allowed phones.
pub const ALPN: &[u8] = b"kith/0";

/// ALPN for redeeming an invite. Kept separate so [`ALPN`] never deals with
/// phones that aren't allowed yet.
pub const PAIR_ALPN: &[u8] = b"kith-pair/0";

/// URL scheme of [`AddLink`]s.
pub const LINK_SCHEME: &str = "kith";

/// QUIC application error codes, used both to close connections and to
/// reset or stop streams.
pub mod close_code {
    use iroh::endpoint::VarInt;

    /// Normal close, e.g. by the phone after it has read the pairing reply.
    pub const OK: VarInt = VarInt::from_u32(0);

    /// Connection on [`ALPN`](crate::ALPN) from a phone that isn't on the
    /// server's allowed list. The phone should say "not paired" rather than
    /// retrying; [`connect`](crate::connect) reports it as
    /// [`ConnectError::NotPaired`](crate::ConnectError::NotPaired).
    pub const NOT_PAIRED: VarInt = VarInt::from_u32(1);

    /// The peer broke the protocol: a malformed or oversized frame, a
    /// missing stream header, or one that didn't arrive in time. Used for a
    /// single stream (reset) or a whole connection (close).
    pub const PROTOCOL_ERROR: VarInt = VarInt::from_u32(2);

    /// The server failed internally, e.g. its store returned an error.
    /// Retrying later may work.
    pub const SERVER_ERROR: VarInt = VarInt::from_u32(3);

    /// The server has nothing to hand a stream to (no listener, or it is
    /// gone). Stream-level only.
    pub const UNAVAILABLE: VarInt = VarInt::from_u32(4);
}
