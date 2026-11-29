//! Browser-side tunnel: a loopback SOCKS5 server whose connections are
//! carried by a pluggable [`Connector`]: over iroh ([`IrohConnector`]), or
//! for signed apps from files on the phone ([`SignedApps`]), both behind
//! an [`AppRouter`].

pub mod addr_book;
pub mod bundle;
pub mod connector;
pub mod iroh_connector;
mod ranged;
pub mod share;
pub mod signed;
pub mod socks;
pub mod tls;

pub use bundle::Bundle;
pub use connector::{BoxStream, ConnectError, Connector};
pub use iroh_connector::{
    AddLinkError, ConnectionState, IrohConnector, PathKind, Probe, Protocol, ServerStatus,
    TargetId, host_for, id_from_host,
};
pub use share::ShareClient;
pub use signed::{
    AppInfo, AppRouter, BundleAdded, CheckOutcome, FailureKind, LastCheck, SignedAppError,
    SignedApps, Source, UpdateCheck,
};
pub use socks::{Auth, Credentials, Password, SocksServer};
pub use tls::LocalCa;

// Re-exported so users get the exact versions the connector was built with.
pub use iroh;
pub use iroh_tickets;
pub use kith_proto;
