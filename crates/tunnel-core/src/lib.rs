//! Browser-side tunnel: a loopback SOCKS5 server whose connections are
//! carried by a pluggable [`Connector`].

pub mod addr_book;
pub mod connector;
pub mod iroh_connector;
pub mod socks;

pub use connector::{BoxStream, ConnectError, Connector, DirectConnector, HostMap};
pub use iroh_connector::{
    AddLinkError, ConnectionState, IrohConnector, PathKind, Probe, Protocol, ServerStatus,
    host_for, id_from_host,
};
pub use socks::{Credentials, SocksServer};

// Re-exported so users get the exact versions the connector was built with.
pub use iroh;
pub use iroh_tickets;
pub use kith_proto;
