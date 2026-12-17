//! v6cast-net: the network engine.
//!
//! * [`Server`] and [`Client`]: QUIC (quinn) over dual-stack IPv6 sockets:
//!   IPv6 first, IPv4 as mapped addresses ([`addr`]) for VPNs and local
//!   networks. Media uses unreliable QUIC datagrams; the control channel is
//!   one reliable stream.
//! * Authentication: per-instance self-signed TLS 1.3 certificate and a
//!   pre-shared [`GroupToken`] that each side proves it knows, bound to the
//!   TLS session, on the first stream ([`auth`]). The token never goes on the
//!   wire. A wrong proof closes the connection at once.
//! * [`FanOut`]: one encoded stream copied to every viewer; a slow viewer
//!   skips frames instead of delaying the others.
//! * [`discovery`]: stable IPv6 global address of the active interface and a
//!   monitor that publishes the endpoint when the prefix or interface changes.
//! * [`telemetry`]: RTT, loss, jitter and bandwidth for the TelemetryReport.

#![forbid(unsafe_code)]

pub mod addr;
pub mod auth;
pub mod discovery;
mod endpoint;
pub mod error;
pub mod fanout;
mod session;
pub mod telemetry;
pub mod tls;
mod token;

pub use discovery::{EndpointMonitor, PublicEndpoint};
pub use endpoint::{Client, ClientConfig, Server, ServerConfig, SocketBuffers, TransportSettings};
pub use error::{close_code, NetError, Result};
pub use fanout::{BroadcastReport, DatagramSink, FanOut, SubscriberId, SubscriberStats};
pub use session::Session;
pub use telemetry::{PathSnapshot, ReceiverTelemetry, SequenceTracker};
pub use token::{GroupToken, MIN_TOKEN_LEN};
