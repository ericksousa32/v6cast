//! Control messages sent on the reliable QUIC stream.
//!
//! Framing: a `u32` big-endian body length, then the body. The body starts with a
//! one-byte message type followed by the message fields. Body length is limited to
//! [`MAX_CONTROL_FRAME`], so a peer cannot make the receiver buffer unbounded data.

use crate::codec::{Reader, Writer};
use crate::error::{invalid, ProtocolError, Result};

/// Version negotiated in [`Hello`]; a peer with another version is rejected.
///
/// 2: [`AudioConfig`] added (a version 1 peer would drop the connection on it).
/// 3: [`Audience`] added.
/// 4: [`Hello`] and [`HelloAck`] carry proofs of the group token instead of
///    the token itself.
pub const CONTROL_VERSION: u16 = 4;

/// Largest control frame body in bytes.
pub const MAX_CONTROL_FRAME: usize = 16 * 1024;

/// Length of the frame prefix.
pub const FRAME_PREFIX_LEN: usize = 4;

/// Largest group token in bytes.
pub const MAX_TOKEN_LEN: usize = 255;

/// Length of the token proofs in [`Hello`] and [`HelloAck`] (an HMAC-SHA256).
pub const PROOF_LEN: usize = 32;

/// Largest peer display name in bytes (UTF-8).
pub const MAX_PEER_NAME_LEN: usize = 64;

mod msg_type {
    pub const HELLO: u8 = 0x01;
    pub const HELLO_ACK: u8 = 0x02;
    pub const STREAM_CONFIG: u8 = 0x10;
    pub const PRESET_REQUEST: u8 = 0x11;
    pub const KEYFRAME_REQUEST: u8 = 0x12;
    pub const AUDIO_CONFIG: u8 = 0x13;
    pub const AUDIENCE: u8 = 0x14;
    pub const TELEMETRY_REPORT: u8 = 0x20;
}

/// Resolution preset. The effective size follows the source aspect ratio and
/// is announced in [`StreamConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Preset {
    P720,
    P1080,
    P1440,
    /// Capture size, downscaled to fit 2560x1440.
    Native,
}

impl Preset {
    fn to_wire(self) -> u8 {
        match self {
            Preset::P720 => 1,
            Preset::P1080 => 2,
            Preset::P1440 => 3,
            Preset::Native => 4,
        }
    }

    fn from_wire(v: u8) -> Result<Self> {
        Ok(match v {
            1 => Preset::P720,
            2 => Preset::P1080,
            3 => Preset::P1440,
            4 => Preset::Native,
            _ => return Err(invalid("preset", "unknown value")),
        })
    }
}

/// Target frame rate. Encoded as the number of frames per second.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameRate {
    Fps30,
    Fps60,
}

impl FrameRate {
    pub fn fps(self) -> u8 {
        match self {
            FrameRate::Fps30 => 30,
            FrameRate::Fps60 => 60,
        }
    }

    fn from_wire(v: u8) -> Result<Self> {
        match v {
            30 => Ok(FrameRate::Fps30),
            60 => Ok(FrameRate::Fps60),
            _ => Err(invalid("frame_rate", "must be 30 or 60")),
        }
    }
}

/// Video codec of the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
}

impl Codec {
    fn to_wire(self) -> u8 {
        match self {
            Codec::H264 => 1,
        }
    }

    fn from_wire(v: u8) -> Result<Self> {
        match v {
            1 => Ok(Codec::H264),
            _ => Err(invalid("codec", "unknown value")),
        }
    }
}

/// Why the host sends no audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioOff {
    /// The host turned audio off.
    Disabled,
    /// A shared window's own audio cannot be taken apart from the rest on
    /// the host's system (or the window's application is not known).
    WindowAudioUnavailable,
    /// The host has no output device to capture.
    NoDevice,
    /// The host's build or platform has no audio capture.
    NotSupported,
    /// The capture failed to start.
    Failed,
}

impl AudioOff {
    fn to_wire(self) -> u8 {
        match self {
            AudioOff::Disabled => 0,
            AudioOff::WindowAudioUnavailable => 1,
            AudioOff::NoDevice => 2,
            AudioOff::NotSupported => 3,
            AudioOff::Failed => 4,
        }
    }

    fn from_wire(v: u8) -> Result<Self> {
        match v {
            0 => Ok(AudioOff::Disabled),
            1 => Ok(AudioOff::WindowAudioUnavailable),
            2 => Ok(AudioOff::NoDevice),
            3 => Ok(AudioOff::NotSupported),
            4 => Ok(AudioOff::Failed),
            _ => Err(invalid("audio_off", "unknown value")),
        }
    }
}

/// The Opus stream's parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OpusConfig {
    /// Samples a second per channel (48 000).
    pub sample_rate: u32,
    /// 1 or 2, interleaved.
    pub channels: u8,
    /// Duration of each packet in microseconds (10 000).
    pub frame_us: u32,
    /// The encoder's target in bit/s.
    pub bitrate_bps: u32,
}

/// The host's audio, sent once to each viewer when it joins, before any audio
/// frame. Audio frames are `MediaKind::Audio` datagrams, one Opus packet each
/// (no fragmentation needed), timestamped on the video's clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioConfig {
    Off(AudioOff),
    Opus(OpusConfig),
}

/// How many viewers watch the host, the receiver included. Sent by the host
/// to every viewer watching whenever one joins or leaves, so each can tell
/// when someone comes or goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Audience {
    pub viewers: u16,
}

/// First message of a connection, from the connecting peer.
///
/// The group token itself never goes on the wire: `proof` shows that the
/// peer knows it, bound to this one connection (see `v6cast_net::auth`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub protocol_version: u16,
    pub proof: [u8; PROOF_LEN],
    pub peer_name: String,
}

/// Accepting peer's answer after the connecting peer's proof checked out,
/// with the accepting peer's own proof of the token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloAck {
    pub protocol_version: u16,
    pub session_id: u64,
    pub proof: [u8; PROOF_LEN],
    pub peer_name: String,
}

/// Sender announces the stream it is about to send. Sent again whenever the
/// effective size changes (new preset, resized window, adaptive downscale).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamConfig {
    pub preset: Preset,
    pub frame_rate: FrameRate,
    /// Effective encoded width in pixels, after aspect-preserving scaling.
    pub width: u16,
    /// Effective encoded height in pixels.
    pub height: u16,
    pub codec: Codec,
}

/// A viewer asks the sender for another preset or frame rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresetRequest {
    pub preset: Preset,
    pub frame_rate: FrameRate,
}

/// A viewer lost frames and needs a keyframe (PLI/IDR).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyframeRequest {
    /// Last frame the viewer reassembled completely, if any.
    pub last_complete_frame_id: Option<u32>,
}

/// Receiver-side network measurements, sent back to the sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelemetryReport {
    pub rtt_us: u32,
    pub jitter_us: u32,
    /// Datagram loss in parts per million (0..=1_000_000).
    pub loss_ppm: u32,
    /// Estimated receive bandwidth in bits per second.
    pub bandwidth_bps: u64,
}

/// Every control message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlMessage {
    Hello(Hello),
    HelloAck(HelloAck),
    StreamConfig(StreamConfig),
    PresetRequest(PresetRequest),
    KeyframeRequest(KeyframeRequest),
    TelemetryReport(TelemetryReport),
    AudioConfig(AudioConfig),
    Audience(Audience),
}

fn check_opus(c: &OpusConfig) -> Result<()> {
    if c.sample_rate == 0 {
        return Err(invalid("sample_rate", "must be non-zero"));
    }
    if !(1..=2).contains(&c.channels) {
        return Err(invalid("channels", "must be 1 or 2"));
    }
    if c.frame_us == 0 {
        return Err(invalid("frame_us", "must be non-zero"));
    }
    Ok(())
}

fn check_name(name: &str) -> Result<()> {
    if name.len() > MAX_PEER_NAME_LEN {
        return Err(invalid("peer_name", "too long"));
    }
    Ok(())
}

fn check_dimension(field: &'static str, v: u16) -> Result<()> {
    if v == 0 {
        return Err(invalid(field, "must be non-zero"));
    }
    Ok(())
}

impl ControlMessage {
    /// Encodes the message as a complete frame (length prefix and body).
    ///
    /// Fails only for values that the decoder would reject, such as an
    /// oversized name, a zero dimension or a loss above 100 %.
    pub fn encode_frame(&self) -> Result<Vec<u8>> {
        let mut w = Writer::with_capacity(64);
        w.u32(0); // length placeholder
        match self {
            ControlMessage::Hello(m) => {
                check_name(&m.peer_name)?;
                w.u8(msg_type::HELLO);
                w.u16(m.protocol_version);
                w.bytes(&m.proof);
                w.short_bytes(m.peer_name.as_bytes());
            }
            ControlMessage::HelloAck(m) => {
                check_name(&m.peer_name)?;
                w.u8(msg_type::HELLO_ACK);
                w.u16(m.protocol_version);
                w.u64(m.session_id);
                w.bytes(&m.proof);
                w.short_bytes(m.peer_name.as_bytes());
            }
            ControlMessage::StreamConfig(m) => {
                check_dimension("width", m.width)?;
                check_dimension("height", m.height)?;
                w.u8(msg_type::STREAM_CONFIG);
                w.u8(m.preset.to_wire());
                w.u8(m.frame_rate.fps());
                w.u16(m.width);
                w.u16(m.height);
                w.u8(m.codec.to_wire());
            }
            ControlMessage::PresetRequest(m) => {
                w.u8(msg_type::PRESET_REQUEST);
                w.u8(m.preset.to_wire());
                w.u8(m.frame_rate.fps());
            }
            ControlMessage::KeyframeRequest(m) => {
                w.u8(msg_type::KEYFRAME_REQUEST);
                match m.last_complete_frame_id {
                    Some(id) => {
                        w.u8(1);
                        w.u32(id);
                    }
                    None => w.u8(0),
                }
            }
            ControlMessage::TelemetryReport(m) => {
                if m.loss_ppm > 1_000_000 {
                    return Err(invalid("loss_ppm", "above 1_000_000"));
                }
                w.u8(msg_type::TELEMETRY_REPORT);
                w.u32(m.rtt_us);
                w.u32(m.jitter_us);
                w.u32(m.loss_ppm);
                w.u64(m.bandwidth_bps);
            }
            ControlMessage::AudioConfig(m) => {
                w.u8(msg_type::AUDIO_CONFIG);
                match m {
                    AudioConfig::Off(reason) => {
                        w.u8(0);
                        w.u8(reason.to_wire());
                    }
                    AudioConfig::Opus(c) => {
                        check_opus(c)?;
                        w.u8(1);
                        w.u32(c.sample_rate);
                        w.u8(c.channels);
                        w.u32(c.frame_us);
                        w.u32(c.bitrate_bps);
                    }
                }
            }
            ControlMessage::Audience(m) => {
                w.u8(msg_type::AUDIENCE);
                w.u16(m.viewers);
            }
        }
        let body_len = w.buf.len() - FRAME_PREFIX_LEN;
        // Every message above is far below the limit; keep the check as a guard.
        if body_len > MAX_CONTROL_FRAME {
            return Err(ProtocolError::BadFrameLength {
                len: body_len,
                max: MAX_CONTROL_FRAME,
            });
        }
        w.buf[..FRAME_PREFIX_LEN].copy_from_slice(&(body_len as u32).to_be_bytes());
        Ok(w.buf)
    }

    /// Validates a frame length prefix before the body is read.
    pub fn body_len(prefix: [u8; FRAME_PREFIX_LEN]) -> Result<usize> {
        let len = u32::from_be_bytes(prefix) as usize;
        if len == 0 || len > MAX_CONTROL_FRAME {
            return Err(ProtocolError::BadFrameLength {
                len,
                max: MAX_CONTROL_FRAME,
            });
        }
        Ok(len)
    }

    /// Decodes a frame body (message type and fields, without the length prefix).
    pub fn decode_body(body: &[u8]) -> Result<Self> {
        let mut r = Reader::new(body);
        let msg = match r.u8()? {
            msg_type::HELLO => ControlMessage::Hello(Hello {
                protocol_version: r.u16()?,
                proof: r.array()?,
                peer_name: r.short_str("peer_name", MAX_PEER_NAME_LEN)?,
            }),
            msg_type::HELLO_ACK => ControlMessage::HelloAck(HelloAck {
                protocol_version: r.u16()?,
                session_id: r.u64()?,
                proof: r.array()?,
                peer_name: r.short_str("peer_name", MAX_PEER_NAME_LEN)?,
            }),
            msg_type::STREAM_CONFIG => {
                let m = StreamConfig {
                    preset: Preset::from_wire(r.u8()?)?,
                    frame_rate: FrameRate::from_wire(r.u8()?)?,
                    width: r.u16()?,
                    height: r.u16()?,
                    codec: Codec::from_wire(r.u8()?)?,
                };
                check_dimension("width", m.width)?;
                check_dimension("height", m.height)?;
                ControlMessage::StreamConfig(m)
            }
            msg_type::PRESET_REQUEST => ControlMessage::PresetRequest(PresetRequest {
                preset: Preset::from_wire(r.u8()?)?,
                frame_rate: FrameRate::from_wire(r.u8()?)?,
            }),
            msg_type::KEYFRAME_REQUEST => {
                let last_complete_frame_id = match r.u8()? {
                    0 => None,
                    1 => Some(r.u32()?),
                    _ => return Err(invalid("last_complete_frame_id", "bad presence flag")),
                };
                ControlMessage::KeyframeRequest(KeyframeRequest {
                    last_complete_frame_id,
                })
            }
            msg_type::TELEMETRY_REPORT => {
                let m = TelemetryReport {
                    rtt_us: r.u32()?,
                    jitter_us: r.u32()?,
                    loss_ppm: r.u32()?,
                    bandwidth_bps: r.u64()?,
                };
                if m.loss_ppm > 1_000_000 {
                    return Err(invalid("loss_ppm", "above 1_000_000"));
                }
                ControlMessage::TelemetryReport(m)
            }
            msg_type::AUDIO_CONFIG => ControlMessage::AudioConfig(match r.u8()? {
                0 => AudioConfig::Off(AudioOff::from_wire(r.u8()?)?),
                1 => {
                    let c = OpusConfig {
                        sample_rate: r.u32()?,
                        channels: r.u8()?,
                        frame_us: r.u32()?,
                        bitrate_bps: r.u32()?,
                    };
                    check_opus(&c)?;
                    AudioConfig::Opus(c)
                }
                _ => return Err(invalid("audio_codec", "unknown value")),
            }),
            msg_type::AUDIENCE => ControlMessage::Audience(Audience { viewers: r.u16()? }),
            other => return Err(ProtocolError::UnknownMessageType(other)),
        };
        r.finish()?;
        Ok(msg)
    }

    /// Decodes the first frame in `buf`, if it is complete.
    ///
    /// Returns `Ok(None)` when more bytes are needed and `Ok(Some((msg, used)))`
    /// with the number of bytes consumed otherwise.
    pub fn decode_frame(buf: &[u8]) -> Result<Option<(Self, usize)>> {
        let Some(prefix) = buf.get(..FRAME_PREFIX_LEN) else {
            return Ok(None);
        };
        let mut p = [0u8; FRAME_PREFIX_LEN];
        p.copy_from_slice(prefix);
        let len = Self::body_len(p)?;
        let Some(body) = buf.get(FRAME_PREFIX_LEN..FRAME_PREFIX_LEN + len) else {
            return Ok(None);
        };
        Ok(Some((Self::decode_body(body)?, FRAME_PREFIX_LEN + len)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples() -> Vec<ControlMessage> {
        vec![
            ControlMessage::Hello(Hello {
                protocol_version: CONTROL_VERSION,
                proof: [0xA5; PROOF_LEN],
                peer_name: "desktop".into(),
            }),
            ControlMessage::Hello(Hello {
                protocol_version: CONTROL_VERSION,
                proof: [0; PROOF_LEN],
                peer_name: String::new(),
            }),
            ControlMessage::HelloAck(HelloAck {
                protocol_version: CONTROL_VERSION,
                session_id: u64::MAX,
                proof: [0xFF; PROOF_LEN],
                peer_name: "Ünïcode 名前".into(),
            }),
            ControlMessage::StreamConfig(StreamConfig {
                preset: Preset::P1440,
                frame_rate: FrameRate::Fps60,
                width: 2304,
                height: 1440,
                codec: Codec::H264,
            }),
            ControlMessage::PresetRequest(PresetRequest {
                preset: Preset::Native,
                frame_rate: FrameRate::Fps30,
            }),
            ControlMessage::KeyframeRequest(KeyframeRequest {
                last_complete_frame_id: Some(41),
            }),
            ControlMessage::KeyframeRequest(KeyframeRequest {
                last_complete_frame_id: None,
            }),
            ControlMessage::TelemetryReport(TelemetryReport {
                rtt_us: 12_500,
                jitter_us: 800,
                loss_ppm: 1_000_000,
                bandwidth_bps: 25_000_000,
            }),
            ControlMessage::AudioConfig(AudioConfig::Opus(OpusConfig {
                sample_rate: 48_000,
                channels: 2,
                frame_us: 10_000,
                bitrate_bps: 128_000,
            })),
            ControlMessage::AudioConfig(AudioConfig::Off(AudioOff::Disabled)),
            ControlMessage::AudioConfig(AudioConfig::Off(AudioOff::WindowAudioUnavailable)),
            ControlMessage::AudioConfig(AudioConfig::Off(AudioOff::Failed)),
            ControlMessage::Audience(Audience { viewers: 0 }),
            ControlMessage::Audience(Audience { viewers: u16::MAX }),
        ]
    }

    #[test]
    fn bad_audio_configs_are_refused_both_ways() {
        let good = OpusConfig {
            sample_rate: 48_000,
            channels: 2,
            frame_us: 10_000,
            bitrate_bps: 128_000,
        };
        for bad in [
            OpusConfig {
                sample_rate: 0,
                ..good
            },
            OpusConfig {
                channels: 0,
                ..good
            },
            OpusConfig {
                channels: 3,
                ..good
            },
            OpusConfig {
                frame_us: 0,
                ..good
            },
        ] {
            let msg = ControlMessage::AudioConfig(AudioConfig::Opus(bad));
            assert!(msg.encode_frame().is_err(), "{bad:?} encoded");
        }
        // Unknown codec and unknown reason.
        for body in [
            &[msg_type::AUDIO_CONFIG, 7][..],
            &[msg_type::AUDIO_CONFIG, 0, 9],
        ] {
            assert!(
                ControlMessage::decode_body(body).is_err(),
                "{body:?} decoded"
            );
        }
        // A zero channel count on the wire.
        let mut body = vec![msg_type::AUDIO_CONFIG, 1];
        body.extend_from_slice(&48_000u32.to_be_bytes());
        body.push(0);
        body.extend_from_slice(&10_000u32.to_be_bytes());
        body.extend_from_slice(&128_000u32.to_be_bytes());
        assert!(ControlMessage::decode_body(&body).is_err());
        body[6] = 2;
        assert!(ControlMessage::decode_body(&body).is_ok());
    }

    #[test]
    fn every_message_roundtrips() {
        for msg in samples() {
            let frame = msg.encode_frame().unwrap();
            let (decoded, used) = ControlMessage::decode_frame(&frame).unwrap().unwrap();
            assert_eq!(decoded, msg);
            assert_eq!(used, frame.len());
        }
    }

    #[test]
    fn partial_frames_ask_for_more_bytes() {
        let frame = samples()[0].encode_frame().unwrap();
        for len in 0..frame.len() {
            assert_eq!(
                ControlMessage::decode_frame(&frame[..len]),
                Ok(None),
                "len {len}"
            );
        }
    }

    #[test]
    fn back_to_back_frames_decode_in_order() {
        let mut buf = Vec::new();
        for msg in samples() {
            buf.extend(msg.encode_frame().unwrap());
        }
        let mut decoded = Vec::new();
        let mut rest = &buf[..];
        while let Some((msg, used)) = ControlMessage::decode_frame(rest).unwrap() {
            decoded.push(msg);
            rest = &rest[used..];
        }
        assert!(rest.is_empty());
        assert_eq!(decoded, samples());
    }

    #[test]
    fn truncated_bodies_are_errors() {
        for msg in samples() {
            let frame = msg.encode_frame().unwrap();
            let body = &frame[FRAME_PREFIX_LEN..];
            for len in 0..body.len() {
                assert!(ControlMessage::decode_body(&body[..len]).is_err());
            }
        }
    }

    #[test]
    fn frame_length_limits() {
        assert!(ControlMessage::body_len(0u32.to_be_bytes()).is_err());
        assert!(ControlMessage::body_len((MAX_CONTROL_FRAME as u32 + 1).to_be_bytes()).is_err());
        assert_eq!(
            ControlMessage::body_len((MAX_CONTROL_FRAME as u32).to_be_bytes()),
            Ok(MAX_CONTROL_FRAME)
        );
        // A hostile prefix is rejected before any body is buffered.
        assert!(ControlMessage::decode_frame(&u32::MAX.to_be_bytes()).is_err());
    }

    #[test]
    fn invalid_values_are_rejected() {
        let bodies: [&[u8]; 7] = [
            &[0x7f],                                          // unknown type
            &[msg_type::STREAM_CONFIG, 9, 60, 0, 1, 0, 1, 1], // bad preset
            &[msg_type::STREAM_CONFIG, 1, 25, 0, 1, 0, 1, 1], // bad fps
            &[msg_type::STREAM_CONFIG, 1, 60, 0, 0, 0, 1, 1], // zero width
            &[msg_type::STREAM_CONFIG, 1, 60, 0, 1, 0, 1, 7], // bad codec
            &[msg_type::KEYFRAME_REQUEST, 2],                 // bad option flag
            &[msg_type::PRESET_REQUEST, 1, 60, 0],            // trailing byte
        ];
        for body in bodies {
            assert!(ControlMessage::decode_body(body).is_err(), "{body:?}");
        }
        let mut loss = vec![msg_type::TELEMETRY_REPORT];
        loss.extend([0; 8]);
        loss.extend(1_000_001u32.to_be_bytes());
        loss.extend([0; 8]);
        assert!(ControlMessage::decode_body(&loss).is_err());
    }

    #[test]
    fn encoder_refuses_values_the_decoder_rejects() {
        let long_hello_name = ControlMessage::Hello(Hello {
            protocol_version: 1,
            proof: [0; PROOF_LEN],
            peer_name: "x".repeat(MAX_PEER_NAME_LEN + 1),
        });
        assert!(long_hello_name.encode_frame().is_err());
        let long_name = ControlMessage::HelloAck(HelloAck {
            protocol_version: 1,
            session_id: 1,
            proof: [0; PROOF_LEN],
            peer_name: "x".repeat(MAX_PEER_NAME_LEN + 1),
        });
        assert!(long_name.encode_frame().is_err());
        let zero = ControlMessage::StreamConfig(StreamConfig {
            preset: Preset::P720,
            frame_rate: FrameRate::Fps30,
            width: 0,
            height: 720,
            codec: Codec::H264,
        });
        assert!(zero.encode_frame().is_err());
    }

    #[test]
    fn random_bytes_never_panic() {
        // Small deterministic generator; the decoder must return, not panic.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..20_000 {
            let len = (next() % 48) as usize;
            let bytes: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let _ = ControlMessage::decode_body(&bytes);
            let _ = ControlMessage::decode_frame(&bytes);
            let _ = crate::media::decode_datagram(&bytes);
        }
    }
}
