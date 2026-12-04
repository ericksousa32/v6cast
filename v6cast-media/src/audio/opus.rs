//! Opus coding of the shared audio.
//!
//! The capture gives interleaved stereo `f32` samples at 48 kHz in chunks of
//! any length ([`super::AudioChunk`]). [`OpusEncoder`] cuts them into 10 ms
//! frames ([`FRAME`]) and codes each one into an Opus packet small enough for
//! one datagram (about 160 bytes at the default 128 kbit/s). [`OpusDecoder`]
//! turns packets back into samples and fills a lost packet's 10 ms with
//! Opus's own concealment.
//!
//! The encoder runs in Opus's restricted low-delay mode: the codec adds 2.5 ms
//! of lookahead on top of the frame, against 6.5 ms in its general audio mode,
//! which keeps the sound close to the picture. That mode only uses Opus's
//! MDCT layer (CELT), so the in-band redundancy of its speech layer is not
//! available; a lost packet is concealed instead, which is hard to hear for
//! the isolated losses a screen share sees. During silence the encoder sends
//! almost nothing (discontinuous transmission, DTX): those packets are marked
//! [`EncodedAudio::silent`].
//!
//! libopus is built from the sources bundled with the `opusic-sys` crate
//! (CMake), so nothing has to be installed on Linux or Windows.

use std::time::Duration;

use opus::{Application, Bitrate, Channels};
use thiserror::Error;

use super::{CHANNELS, SAMPLE_RATE};

/// Length of one coded frame.
pub const FRAME: Duration = Duration::from_millis(10);
/// Samples per channel in one frame (10 ms at 48 kHz).
pub const FRAME_SAMPLES: usize = (SAMPLE_RATE / 100) as usize;
/// Interleaved samples in one frame.
const FRAME_LEN: usize = FRAME_SAMPLES * CHANNELS as usize;
/// Default bitrate: transparent stereo music in Opus's MDCT mode.
pub const DEFAULT_BITRATE: u32 = 128_000;
/// Bitrates the encoder accepts, bit/s.
pub const BITRATE_RANGE: std::ops::RangeInclusive<u32> = 32_000..=256_000;
/// Largest packet libopus writes for one frame (RFC 6716: 1275 bytes per
/// frame, plus the table of contents).
const MAX_PACKET: usize = 1276;
/// Packets up to this size carry no sound: Opus's DTX marker.
const DTX_PACKET: usize = 2;
/// A chunk whose timestamp is further than this from where the previous
/// samples end starts a new timeline (a gap or a jump in the capture).
const RESYNC: Duration = FRAME;

#[derive(Debug, Error)]
pub enum AudioCodecError {
    #[error("Opus {what}: {message}")]
    Opus { what: &'static str, message: String },
    #[error("bitrate {0} bit/s is outside 32000..=256000")]
    Bitrate(u32),
    #[error("{0}")]
    BadInput(&'static str),
}

fn opus_error(what: &'static str) -> impl FnOnce(opus::Error) -> AudioCodecError {
    move |e| AudioCodecError::Opus {
        what,
        message: e.to_string(),
    }
}

/// One coded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedAudio {
    /// The Opus packet.
    pub data: Vec<u8>,
    /// Capture time of the frame's first sample, microseconds since the
    /// session's epoch.
    pub timestamp_us: u64,
    /// A DTX packet: the frame is silence, and the packet may be left out;
    /// the decoder fills a gap with silence or comfort noise.
    pub silent: bool,
}

/// Opus encoder for 48 kHz stereo, 10 ms frames.
pub struct OpusEncoder {
    inner: opus::Encoder,
    bitrate: u32,
    /// Samples waiting for a whole frame, interleaved.
    pending: Vec<f32>,
    /// Capture time of `pending[0]`, or where the next sample goes when
    /// none waits. `None` before the first chunk.
    pending_start_us: Option<u64>,
    out: Vec<u8>,
}

impl std::fmt::Debug for OpusEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpusEncoder")
            .field("bitrate", &self.bitrate)
            .field("pending", &(self.pending.len() / CHANNELS as usize))
            .finish()
    }
}

fn samples_to_us(samples: usize) -> u64 {
    samples as u64 * 1_000_000 / u64::from(SAMPLE_RATE)
}

impl OpusEncoder {
    /// An encoder at `bitrate_bps` (see [`BITRATE_RANGE`]).
    pub fn new(bitrate_bps: u32) -> Result<Self, AudioCodecError> {
        let mut inner = opus::Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::LowDelay)
            .map_err(opus_error("encoder"))?;
        inner.set_dtx(true).map_err(opus_error("DTX"))?;
        let mut encoder = Self {
            inner,
            bitrate: 0,
            pending: Vec::with_capacity(FRAME_LEN * 2),
            pending_start_us: None,
            out: vec![0; MAX_PACKET],
        };
        encoder.set_bitrate(bitrate_bps)?;
        Ok(encoder)
    }

    pub fn bitrate(&self) -> u32 {
        self.bitrate
    }

    /// Changes the bitrate from the next frame on.
    pub fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), AudioCodecError> {
        if !BITRATE_RANGE.contains(&bitrate_bps) {
            return Err(AudioCodecError::Bitrate(bitrate_bps));
        }
        self.inner
            .set_bitrate(Bitrate::Bits(bitrate_bps as i32))
            .map_err(opus_error("bitrate"))?;
        self.bitrate = bitrate_bps;
        Ok(())
    }

    /// The delay the codec adds on top of the frame.
    pub fn lookahead(&mut self) -> Duration {
        let samples = self.inner.get_lookahead().unwrap_or(0).max(0) as usize;
        Duration::from_micros(samples_to_us(samples))
    }

    /// Takes interleaved stereo samples captured at `timestamp_us` (their
    /// first sample) and returns a packet for each frame they complete.
    /// Samples that do not fill a frame wait for the next call.
    ///
    /// The frames' timestamps follow the samples, not each chunk's own
    /// timestamp, so the capture's jitter does not reach them. A chunk that
    /// does not follow on from the previous ones (more than 10 ms off, a gap
    /// or a jump in the capture) moves the timeline to its own timestamp;
    /// the samples already waiting keep their place just before it.
    pub fn push(
        &mut self,
        samples: &[f32],
        timestamp_us: u64,
    ) -> Result<Vec<EncodedAudio>, AudioCodecError> {
        if !samples.len().is_multiple_of(CHANNELS as usize) {
            return Err(AudioCodecError::BadInput(
                "audio samples must be interleaved stereo pairs",
            ));
        }
        let waiting = samples_to_us(self.pending.len() / CHANNELS as usize);
        let mut start = match self.pending_start_us {
            Some(start)
                if (start + waiting).abs_diff(timestamp_us) <= RESYNC.as_micros() as u64 =>
            {
                start
            }
            _ => timestamp_us.saturating_sub(waiting),
        };
        self.pending.extend_from_slice(samples);

        let mut packets = Vec::with_capacity(self.pending.len() / FRAME_LEN);
        let mut used = 0;
        while self.pending.len() - used >= FRAME_LEN {
            let frame = &self.pending[used..used + FRAME_LEN];
            let len = self
                .inner
                .encode_float(frame, &mut self.out)
                .map_err(opus_error("encode"))?;
            packets.push(EncodedAudio {
                data: self.out[..len].to_vec(),
                timestamp_us: start,
                silent: len <= DTX_PACKET,
            });
            used += FRAME_LEN;
            start += samples_to_us(FRAME_SAMPLES);
        }
        self.pending.drain(..used);
        self.pending_start_us = Some(start);
        Ok(packets)
    }
}

/// Opus decoder for 48 kHz stereo.
pub struct OpusDecoder {
    inner: opus::Decoder,
    out: Vec<f32>,
}

impl std::fmt::Debug for OpusDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpusDecoder").finish_non_exhaustive()
    }
}

impl OpusDecoder {
    pub fn new() -> Result<Self, AudioCodecError> {
        Ok(Self {
            inner: opus::Decoder::new(SAMPLE_RATE, Channels::Stereo)
                .map_err(opus_error("decoder"))?,
            // The longest Opus packet holds 120 ms.
            out: vec![0.0; FRAME_LEN * 12],
        })
    }

    /// Decodes one packet into interleaved stereo samples.
    pub fn decode(&mut self, packet: &[u8]) -> Result<Vec<f32>, AudioCodecError> {
        if packet.is_empty() {
            return Err(AudioCodecError::BadInput("an empty Opus packet"));
        }
        let n = self
            .inner
            .decode_float(packet, &mut self.out, false)
            .map_err(opus_error("decode"))?;
        Ok(self.out[..n * CHANNELS as usize].to_vec())
    }

    /// Samples for one lost (or left out) frame: Opus's concealment, which
    /// continues the sound and fades it out over consecutive losses, or
    /// silence after a DTX packet.
    pub fn conceal(&mut self) -> Result<Vec<f32>, AudioCodecError> {
        let n = self
            .inner
            .decode_float(&[], &mut self.out[..FRAME_LEN], false)
            .map_err(opus_error("concealment"))?;
        Ok(self.out[..n * CHANNELS as usize].to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `seconds` of a stereo tone, `hz` on the left and `hz * 1.5` on the
    /// right, at `level`.
    fn tone(seconds: f64, hz: f64, level: f32) -> Vec<f32> {
        let n = (seconds * f64::from(SAMPLE_RATE)) as usize;
        let mut out = Vec::with_capacity(n * 2);
        for i in 0..n {
            let t = i as f64 / f64::from(SAMPLE_RATE);
            out.push(level * (2.0 * std::f64::consts::PI * hz * t).sin() as f32);
            out.push(level * (2.0 * std::f64::consts::PI * hz * 1.5 * t).sin() as f32);
        }
        out
    }

    fn encode_all(encoder: &mut OpusEncoder, samples: &[f32], chunk: usize) -> Vec<EncodedAudio> {
        let mut packets = Vec::new();
        let mut t = 0u64;
        for part in samples.chunks(chunk * 2) {
            packets.extend(encoder.push(part, t).unwrap());
            t += samples_to_us(part.len() / 2);
        }
        packets
    }

    /// Signal-to-noise ratio of `decoded` against `source`, in dB, at the
    /// codec delay that fits best.
    fn snr_db(source: &[f32], decoded: &[f32]) -> f64 {
        let usable = source.len().min(decoded.len()) - FRAME_LEN * 2;
        (0..=FRAME_SAMPLES)
            .map(|delay| {
                let (mut signal, mut noise) = (0.0f64, 0.0f64);
                for i in FRAME_LEN..usable - delay * 2 {
                    let s = f64::from(source[i]);
                    let d = f64::from(decoded[i + delay * 2]);
                    signal += s * s;
                    noise += (s - d) * (s - d);
                }
                10.0 * (signal / noise.max(1e-12)).log10()
            })
            .fold(f64::MIN, f64::max)
    }

    #[test]
    fn a_tone_comes_back_through_the_codec() {
        let source = tone(1.0, 440.0, 0.5);
        let mut encoder = OpusEncoder::new(DEFAULT_BITRATE).unwrap();
        let mut decoder = OpusDecoder::new().unwrap();
        let packets = encode_all(&mut encoder, &source, FRAME_SAMPLES);
        assert_eq!(packets.len(), 100, "one packet per 10 ms");
        let mut decoded = Vec::new();
        for p in &packets {
            assert!(!p.silent);
            assert!(
                p.data.len() <= 1200,
                "fits a datagram: {} bytes",
                p.data.len()
            );
            decoded.extend(decoder.decode(&p.data).unwrap());
        }
        assert_eq!(decoded.len(), source.len());
        let snr = snr_db(&source, &decoded);
        assert!(snr > 20.0, "SNR {snr:.1} dB");
    }

    #[test]
    fn the_bitrate_is_about_the_one_asked() {
        let source = tone(2.0, 440.0, 0.5);
        for bitrate in [64_000, DEFAULT_BITRATE] {
            let mut encoder = OpusEncoder::new(bitrate).unwrap();
            let bytes: usize = encode_all(&mut encoder, &source, FRAME_SAMPLES)
                .iter()
                .map(|p| p.data.len())
                .sum();
            let measured = bytes as f64 * 8.0 / 2.0;
            let ratio = measured / f64::from(bitrate);
            assert!(
                (0.6..=1.1).contains(&ratio),
                "{measured:.0} bit/s for {bitrate}"
            );
        }
    }

    #[test]
    fn chunks_of_any_length_make_10_ms_frames_on_the_capture_timeline() {
        let source = tone(0.1, 440.0, 0.5);
        let mut encoder = OpusEncoder::new(DEFAULT_BITRATE).unwrap();
        // PipeWire and WASAPI hand over chunks that do not match the frame.
        let mut packets = Vec::new();
        let start = 1_000_000u64;
        let mut t = start;
        for part in source.chunks(441 * 2) {
            packets.extend(encoder.push(part, t).unwrap());
            t += samples_to_us(part.len() / 2);
        }
        assert_eq!(packets.len(), 10);
        for (i, p) in packets.iter().enumerate() {
            assert_eq!(p.timestamp_us, start + i as u64 * 10_000);
        }
    }

    #[test]
    fn a_gap_in_the_capture_moves_the_timeline() {
        let mut encoder = OpusEncoder::new(DEFAULT_BITRATE).unwrap();
        let half = tone(0.005, 440.0, 0.5);
        assert!(encoder.push(&half, 0).unwrap().is_empty());
        // The next chunk comes 100 ms later: the waiting 5 ms are placed
        // just before it.
        let packets = encoder.push(&half, 100_000).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].timestamp_us, 95_000);
        // A small jitter in the capture's timestamps does not: the frames
        // stay 10 ms apart.
        assert!(encoder.push(&half, 105_400).unwrap().is_empty());
        let packets = encoder.push(&half, 109_700).unwrap();
        assert_eq!(packets[0].timestamp_us, 105_000);
    }

    #[test]
    fn silence_is_sent_as_tiny_dtx_packets() {
        let silence = vec![0.0f32; FRAME_LEN * 100];
        let mut encoder = OpusEncoder::new(DEFAULT_BITRATE).unwrap();
        let packets = encode_all(&mut encoder, &silence, FRAME_SAMPLES);
        // Opus starts DTX after about 200 ms of silence.
        let silent = packets.iter().filter(|p| p.silent).count();
        assert!(
            silent >= 70,
            "{silent} of {} frames marked silent",
            packets.len()
        );
        assert!(packets[packets.len() - 10..].iter().all(|p| p.silent));
        let mut decoder = OpusDecoder::new().unwrap();
        for p in &packets {
            let out = if p.silent {
                decoder.conceal().unwrap()
            } else {
                decoder.decode(&p.data).unwrap()
            };
            assert_eq!(out.len(), FRAME_LEN);
            assert!(out.iter().all(|s| s.abs() < 0.01));
        }
    }

    #[test]
    fn a_lost_packet_is_concealed_with_a_frame_of_sound() {
        let source = tone(0.2, 440.0, 0.5);
        let mut encoder = OpusEncoder::new(DEFAULT_BITRATE).unwrap();
        let packets = encode_all(&mut encoder, &source, FRAME_SAMPLES);
        let mut decoder = OpusDecoder::new().unwrap();
        for p in &packets[..10] {
            decoder.decode(&p.data).unwrap();
        }
        // Packet 10 is lost: the gap gets 10 ms that carry on the tone.
        let concealed = decoder.conceal().unwrap();
        assert_eq!(concealed.len(), FRAME_LEN);
        let energy: f32 = concealed.iter().map(|s| s * s).sum::<f32>() / concealed.len() as f32;
        assert!(energy > 0.01, "concealment is not silence ({energy})");
        // The stream goes on with the next packet.
        assert_eq!(decoder.decode(&packets[11].data).unwrap().len(), FRAME_LEN);
    }

    #[test]
    fn bad_input_is_an_error_not_a_crash() {
        let mut encoder = OpusEncoder::new(DEFAULT_BITRATE).unwrap();
        assert!(matches!(
            encoder.push(&[0.0; 3], 0),
            Err(AudioCodecError::BadInput(_))
        ));
        assert!(matches!(
            OpusEncoder::new(1_000),
            Err(AudioCodecError::Bitrate(1_000))
        ));
        let mut decoder = OpusDecoder::new().unwrap();
        assert!(decoder.decode(&[]).is_err());
        // A packet whose table of contents asks for more frames than it holds.
        assert!(decoder.decode(&[0xFF, 0xFF, 0xFF]).is_err());
    }

    #[test]
    fn the_low_delay_mode_adds_little_lookahead() {
        let mut encoder = OpusEncoder::new(DEFAULT_BITRATE).unwrap();
        assert!(
            encoder.lookahead() <= Duration::from_micros(2_500),
            "{:?}",
            encoder.lookahead()
        );
    }
}
