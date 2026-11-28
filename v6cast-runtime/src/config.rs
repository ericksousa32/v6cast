//! Host and viewer configuration.
//!
//! Both are plain values with defaults from the Etapa 3 plan (keyframe every
//! 2 s, at most one keyframe per 500 ms, telemetry every second). `validate`
//! checks what the network or the media pipeline would otherwise refuse later,
//! or what would make the session misbehave.

use std::net::{Ipv6Addr, SocketAddrV6};
use std::time::Duration;

use v6cast_media::capture::CaptureSource;
use v6cast_media::BackendPreference;
use v6cast_net::GroupToken;
use v6cast_protocol::control::MAX_PEER_NAME_LEN;
use v6cast_protocol::{FrameRate, Preset};

use crate::error::ConfigError;

/// Periodic keyframe interval, measured on the clock.
pub const DEFAULT_KEYFRAME_INTERVAL: Duration = Duration::from_secs(2);
/// Shortest time between two keyframes, however many are asked for.
pub const DEFAULT_KEYFRAME_SPACING: Duration = Duration::from_millis(500);
/// Longest accepted keyframe interval: a late joiner waits up to this long
/// for a picture when its keyframe request is lost.
pub const MAX_KEYFRAME_INTERVAL: Duration = Duration::from_secs(10);
/// How often a viewer sends a telemetry report.
pub const DEFAULT_TELEMETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Settings of a host (the peer that captures and sends).
#[derive(Debug, Clone)]
pub struct HostConfig {
    /// Address and UDP port to listen on (`[::]:port`; port 0 picks one).
    pub bind: SocketAddrV6,
    pub token: GroupToken,
    /// Name sent to viewers in `HelloAck`.
    pub peer_name: String,
    pub source: CaptureSource,
    pub show_cursor: bool,
    /// Only the host changes the preset and frame rate; viewer requests are
    /// reported, not applied.
    pub preset: Preset,
    pub frame_rate: FrameRate,
    pub keyframe_interval: Duration,
    pub keyframe_spacing: Duration,
    pub encoder: BackendPreference,
}

impl HostConfig {
    /// Monitor capture at 1080p60 on `[::]:port`, automatic encoder.
    pub fn new(port: u16, token: GroupToken, peer_name: impl Into<String>) -> Self {
        Self {
            bind: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, port, 0, 0),
            token,
            peer_name: peer_name.into(),
            source: CaptureSource::Monitor,
            show_cursor: true,
            preset: Preset::P1080,
            frame_rate: FrameRate::Fps60,
            keyframe_interval: DEFAULT_KEYFRAME_INTERVAL,
            keyframe_spacing: DEFAULT_KEYFRAME_SPACING,
            encoder: BackendPreference::Auto,
        }
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        validate_peer_name(&self.peer_name)?;
        validate_keyframes(self.keyframe_interval, self.keyframe_spacing)
    }
}

/// Settings of a viewer (the peer that receives and shows).
#[derive(Debug, Clone)]
pub struct ViewerConfig {
    /// The host's global IPv6 address and port.
    pub host: SocketAddrV6,
    pub token: GroupToken,
    /// Name sent to the host in `Hello`.
    pub peer_name: String,
    pub decoder: BackendPreference,
    pub telemetry_interval: Duration,
}

impl ViewerConfig {
    /// Automatic decoder, a telemetry report every second.
    pub fn new(host: SocketAddrV6, token: GroupToken, peer_name: impl Into<String>) -> Self {
        Self {
            host,
            token,
            peer_name: peer_name.into(),
            decoder: BackendPreference::Auto,
            telemetry_interval: DEFAULT_TELEMETRY_INTERVAL,
        }
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        validate_peer_name(&self.peer_name)?;
        let ip = *self.host.ip();
        if ip.is_unspecified() || ip.is_multicast() {
            return Err(ConfigError::UnusableHostAddress(ip));
        }
        if self.host.port() == 0 {
            return Err(ConfigError::ZeroHostPort);
        }
        if self.telemetry_interval.is_zero() {
            return Err(ConfigError::ZeroDuration("telemetry interval"));
        }
        Ok(())
    }
}

fn validate_peer_name(name: &str) -> Result<(), ConfigError> {
    if name.is_empty() {
        return Err(ConfigError::EmptyPeerName);
    }
    if name.len() > MAX_PEER_NAME_LEN {
        return Err(ConfigError::PeerNameTooLong {
            len: name.len(),
            max: MAX_PEER_NAME_LEN,
        });
    }
    Ok(())
}

fn validate_keyframes(interval: Duration, spacing: Duration) -> Result<(), ConfigError> {
    if interval.is_zero() {
        return Err(ConfigError::ZeroDuration("keyframe interval"));
    }
    if spacing.is_zero() {
        return Err(ConfigError::ZeroDuration("keyframe spacing"));
    }
    if interval < spacing {
        return Err(ConfigError::KeyframeIntervalBelowSpacing {
            interval_ms: interval.as_millis(),
            spacing_ms: spacing.as_millis(),
        });
    }
    if interval > MAX_KEYFRAME_INTERVAL {
        return Err(ConfigError::KeyframeIntervalTooLong {
            interval_ms: interval.as_millis(),
            max_ms: MAX_KEYFRAME_INTERVAL.as_millis(),
        });
    }
    Ok(())
}
