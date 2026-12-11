//! Errors of the runtime.

use thiserror::Error;
use v6cast_media::capture::CaptureError;
use v6cast_media::CodecError;
use v6cast_net::NetError;
use v6cast_protocol::ProtocolError;

/// A host or viewer configuration that cannot work.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ConfigError {
    #[error("peer name is empty")]
    EmptyPeerName,
    #[error("peer name is {len} bytes, more than the {max} the protocol allows")]
    PeerNameTooLong { len: usize, max: usize },
    #[error("{0} must be longer than zero")]
    ZeroDuration(&'static str),
    #[error("keyframe interval {interval_ms} ms is shorter than the minimum keyframe spacing {spacing_ms} ms")]
    KeyframeIntervalBelowSpacing { interval_ms: u128, spacing_ms: u128 },
    #[error("keyframe interval {interval_ms} ms is longer than {max_ms} ms; late joiners would wait too long")]
    KeyframeIntervalTooLong { interval_ms: u128, max_ms: u128 },
    /// Durations are printed exactly (`60.000000001s`), so a value just over
    /// the limit does not read as equal to it.
    #[error("telemetry interval {interval:?} is longer than {max:?}")]
    TelemetryIntervalTooLong {
        interval: std::time::Duration,
        max: std::time::Duration,
    },
    #[error("host address {0} cannot be connected to (unspecified, multicast or broadcast)")]
    UnusableHostAddress(std::net::Ipv6Addr),
    #[error("host port is 0")]
    ZeroHostPort,
}

/// Every error the runtime returns.
#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("invalid configuration: {0}")]
    Config(#[from] ConfigError),
    #[error("network: {0}")]
    Net(#[from] NetError),
    #[error("protocol: {0}")]
    Protocol(#[from] ProtocolError),
    #[error("codec: {0}")]
    Codec(#[from] CodecError),
    #[error("capture: {0}")]
    Capture(#[from] CaptureError),
    /// The host's audio encoder did not open.
    #[error("audio: {0}")]
    Audio(#[from] crate::host_audio::AudioThreadError),
    /// A thread or the async runtime could not start.
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    /// A blocking API (`HostSession::start`) was called inside an async
    /// context; it needs a plain thread.
    #[error("called inside an async context; call it from a plain thread")]
    AsyncContext,
    /// The host did not answer, or did not accept the token, in time.
    #[error("the host did not answer within {0:?}")]
    ConnectTimeout(std::time::Duration),
}

/// Result of the runtime.
pub type Result<T, E = RuntimeError> = std::result::Result<T, E>;
