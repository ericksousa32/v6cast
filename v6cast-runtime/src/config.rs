//! Host and viewer configuration.
//!
//! Both are plain values with defaults from the Etapa 3 plan (keyframe every
//! 2 s, at most one keyframe per 500 ms, telemetry every second). `validate`
//! checks what the network or the media pipeline would otherwise refuse later,
//! or what would make the session misbehave.

use std::net::{Ipv6Addr, SocketAddrV6};
use std::time::Duration;

use v6cast_media::capture::CaptureSource;
use v6cast_media::codec::H264Profile;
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
/// Longest accepted telemetry interval. Beyond a minute the host's bitrate
/// control has nothing to work with, and timers built as `now + interval`
/// stay far from `Instant` overflow.
pub const MAX_TELEMETRY_INTERVAL: Duration = Duration::from_secs(60);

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
    /// H.264 profile asked of the encoder. Main (CABAC) by default: VA-API
    /// codes it; openh264 only codes Constrained Baseline and uses that.
    pub h264_profile: H264Profile,
    /// Lower the frame rate, then the preset, when the encoder does not
    /// keep up with the frame rate, and raise them back toward the profile
    /// the host chose once it has room (see [`crate::encoder_load`]). On by
    /// default; off keeps the profile the host chose.
    pub auto_profile: bool,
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
            h264_profile: H264Profile::Main,
            auto_profile: true,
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
    /// The host's address and port: its global IPv6 address, or an IPv4
    /// address mapped (`::ffff:192.0.2.7`, see `v6cast_net::addr`).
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
        let unusable_v4 = ip
            .to_ipv4_mapped()
            .is_some_and(|v4| v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast());
        if ip.is_unspecified() || ip.is_multicast() || unusable_v4 {
            return Err(ConfigError::UnusableHostAddress(ip));
        }
        if self.host.port() == 0 {
            return Err(ConfigError::ZeroHostPort);
        }
        if self.telemetry_interval.is_zero() {
            return Err(ConfigError::ZeroDuration("telemetry interval"));
        }
        if self.telemetry_interval > MAX_TELEMETRY_INTERVAL {
            return Err(ConfigError::TelemetryIntervalTooLong {
                interval: self.telemetry_interval,
                max: MAX_TELEMETRY_INTERVAL,
            });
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

#[cfg(test)]
mod tests {
    use super::*;

    fn token() -> GroupToken {
        GroupToken::new([7u8; 16]).unwrap()
    }

    fn host_addr() -> SocketAddrV6 {
        "[2001:db8::1]:4433".parse().unwrap()
    }

    #[test]
    fn defaults_follow_the_plan_and_are_valid() {
        let host = HostConfig::new(4433, token(), "host");
        assert_eq!(host.bind, "[::]:4433".parse().unwrap());
        assert_eq!(
            (host.preset, host.frame_rate),
            (Preset::P1080, FrameRate::Fps60)
        );
        assert_eq!(host.source, CaptureSource::Monitor);
        assert_eq!(host.keyframe_interval, Duration::from_secs(2));
        assert_eq!(host.h264_profile, H264Profile::Main);
        assert_eq!(host.keyframe_spacing, Duration::from_millis(500));
        assert_eq!(host.encoder, BackendPreference::Auto);
        assert_eq!(host.validate(), Ok(()));
        // Port 0 lets the system pick one, as tests do.
        assert_eq!(HostConfig::new(0, token(), "host").validate(), Ok(()));

        let viewer = ViewerConfig::new(host_addr(), token(), "viewer");
        assert_eq!(viewer.telemetry_interval, Duration::from_secs(1));
        assert_eq!(viewer.decoder, BackendPreference::Auto);
        assert_eq!(viewer.validate(), Ok(()));
        let loopback = ViewerConfig::new("[::1]:4433".parse().unwrap(), token(), "v");
        assert_eq!(loopback.validate(), Ok(()));
    }

    #[test]
    fn peer_names_must_fit_the_protocol() {
        let mut host = HostConfig::new(4433, token(), "");
        assert_eq!(host.validate(), Err(ConfigError::EmptyPeerName));
        host.peer_name = "a".repeat(MAX_PEER_NAME_LEN);
        assert_eq!(host.validate(), Ok(()));
        host.peer_name.push('a');
        assert_eq!(
            host.validate(),
            Err(ConfigError::PeerNameTooLong { len: 65, max: 64 })
        );
        // The limit is in bytes: 32 two-byte characters fit, 33 do not.
        let mut viewer = ViewerConfig::new(host_addr(), token(), "é".repeat(32));
        assert_eq!(viewer.validate(), Ok(()));
        viewer.peer_name.push('é');
        assert!(matches!(
            viewer.validate(),
            Err(ConfigError::PeerNameTooLong { len: 66, .. })
        ));
    }

    #[test]
    fn keyframe_timing_is_checked() {
        let with = |interval_ms, spacing_ms| {
            let mut host = HostConfig::new(4433, token(), "host");
            host.keyframe_interval = Duration::from_millis(interval_ms);
            host.keyframe_spacing = Duration::from_millis(spacing_ms);
            host.validate()
        };
        assert_eq!(with(500, 500), Ok(()));
        assert_eq!(with(10_000, 500), Ok(()));
        assert_eq!(
            with(0, 500),
            Err(ConfigError::ZeroDuration("keyframe interval"))
        );
        assert_eq!(
            with(2000, 0),
            Err(ConfigError::ZeroDuration("keyframe spacing"))
        );
        assert_eq!(
            with(400, 500),
            Err(ConfigError::KeyframeIntervalBelowSpacing {
                interval_ms: 400,
                spacing_ms: 500
            })
        );
        assert_eq!(
            with(10_001, 500),
            Err(ConfigError::KeyframeIntervalTooLong {
                interval_ms: 10_001,
                max_ms: 10_000
            })
        );
    }

    #[test]
    fn a_viewer_needs_a_reachable_host_address() {
        let with = |addr: &str| ViewerConfig::new(addr.parse().unwrap(), token(), "v").validate();
        assert_eq!(
            with("[::]:4433"),
            Err(ConfigError::UnusableHostAddress(Ipv6Addr::UNSPECIFIED))
        );
        assert!(matches!(
            with("[ff02::1]:4433"),
            Err(ConfigError::UnusableHostAddress(_))
        ));
        for v4 in [
            "[::ffff:0.0.0.0]:4433",
            "[::ffff:224.0.0.1]:4433",
            "[::ffff:255.255.255.255]:4433",
        ] {
            assert!(
                matches!(with(v4), Err(ConfigError::UnusableHostAddress(_))),
                "{v4}"
            );
        }
        assert!(with("[::ffff:192.0.2.7]:4433").is_ok(), "a host on IPv4");
        assert_eq!(with("[2001:db8::1]:0"), Err(ConfigError::ZeroHostPort));
        let mut viewer = ViewerConfig::new(host_addr(), token(), "v");
        viewer.telemetry_interval = Duration::ZERO;
        assert_eq!(
            viewer.validate(),
            Err(ConfigError::ZeroDuration("telemetry interval"))
        );
    }

    #[test]
    fn the_telemetry_interval_is_capped_at_a_minute() {
        let with = |interval: Duration| {
            let mut viewer = ViewerConfig::new(host_addr(), token(), "v");
            viewer.telemetry_interval = interval;
            viewer.validate()
        };
        assert_eq!(MAX_TELEMETRY_INTERVAL, Duration::from_secs(60));
        assert_eq!(with(Duration::from_nanos(1)), Ok(()));
        assert_eq!(with(Duration::from_secs(60)), Ok(()));
        let just_over = Duration::from_secs(60) + Duration::from_nanos(1);
        assert_eq!(
            with(just_over),
            Err(ConfigError::TelemetryIntervalTooLong {
                interval: just_over,
                max: MAX_TELEMETRY_INTERVAL
            })
        );
        assert!(matches!(
            with(Duration::MAX),
            Err(ConfigError::TelemetryIntervalTooLong { .. })
        ));
        // Just over the limit does not print as the limit.
        assert_eq!(
            with(just_over).unwrap_err().to_string(),
            "telemetry interval 60.000000001s is longer than 60s"
        );
    }

    #[test]
    fn errors_read_well() {
        let e = ConfigError::KeyframeIntervalBelowSpacing {
            interval_ms: 400,
            spacing_ms: 500,
        };
        assert_eq!(
            e.to_string(),
            "keyframe interval 400 ms is shorter than the minimum keyframe spacing 500 ms"
        );
        let e = crate::RuntimeError::from(ConfigError::ZeroHostPort);
        assert_eq!(e.to_string(), "invalid configuration: host port is 0");
    }
}
