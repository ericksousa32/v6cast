//! The host's audio: capture, Opus, and on to the network, on its own thread.
//!
//! ```text
//! AudioInput --AudioChunk--> audio thread (OpusEncoder) --EncodedAudio--> pump task --> FanOut
//! ```
//!
//! The thread takes the capture's chunks as they come (any length), and the
//! encoder cuts them into 10 ms Opus packets timestamped on the capture's
//! clock, which the video shares ([`v6cast_media::capture::MediaEpoch`]), so
//! the viewer can line the two up. Packets the encoder marks silent (DTX,
//! one or two bytes) are not sent: the viewer conceals the gap, which is what
//! Opus expects. A loopback capture sends nothing while nothing plays, so
//! silence costs no bandwidth either way.
//!
//! Nothing waits on the network: a packet the pump has no room for is
//! dropped and counted, as a datagram the network loses would be.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::mpsc as async_mpsc;
use v6cast_media::audio::opus::{
    AudioCodecError, EncodedAudio, OpusEncoder, DEFAULT_BITRATE, FRAME,
};
use v6cast_media::audio::{
    AudioCapture, AudioChunk, AudioPlan, SilentReason, CHANNELS, SAMPLE_RATE,
};
use v6cast_protocol::{AudioConfig, AudioOff, OpusConfig};

/// How long the thread waits for a chunk before it looks at the stop flag.
const POLL: Duration = Duration::from_millis(20);

/// Where the host's audio comes from.
pub trait AudioInput: Send {
    /// The next chunk, or `None` when none came within `timeout`.
    fn recv_timeout(&mut self, timeout: Duration) -> Option<AudioChunk>;
}

impl AudioInput for AudioCapture {
    fn recv_timeout(&mut self, timeout: Duration) -> Option<AudioChunk> {
        AudioCapture::recv_timeout(self, timeout)
    }
}

/// Chunks given in advance, handed out one per call; then nothing. For
/// tests and examples without a sound device.
#[derive(Debug, Default)]
pub struct ScriptedAudio {
    chunks: VecDeque<AudioChunk>,
}

impl ScriptedAudio {
    pub fn new(chunks: impl IntoIterator<Item = AudioChunk>) -> Self {
        Self {
            chunks: chunks.into_iter().collect(),
        }
    }

    /// `seconds` of a 440 Hz tone at half scale, in 10 ms chunks stamped
    /// from `start_us`.
    pub fn tone(seconds: f64, start_us: u64) -> Self {
        let per_chunk = (SAMPLE_RATE / 100) as usize;
        let chunks = (seconds * 100.0).round() as usize;
        Self::new((0..chunks).map(|c| {
            let samples = (0..per_chunk)
                .flat_map(|i| {
                    let n = (c * per_chunk + i) as f32;
                    let v =
                        0.5 * (2.0 * std::f32::consts::PI * 440.0 * n / SAMPLE_RATE as f32).sin();
                    [v; CHANNELS as usize]
                })
                .collect();
            AudioChunk {
                source: 0,
                samples,
                timestamp_us: start_us + c as u64 * 10_000,
            }
        }))
    }
}

impl AudioInput for ScriptedAudio {
    fn recv_timeout(&mut self, timeout: Duration) -> Option<AudioChunk> {
        let chunk = self.chunks.pop_front();
        if chunk.is_none() {
            std::thread::sleep(timeout);
        }
        chunk
    }
}

/// The host's audio for a session: an input and the Opus bitrate.
pub struct HostAudio {
    input: Box<dyn AudioInput>,
    bitrate_bps: u32,
}

impl std::fmt::Debug for HostAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostAudio")
            .field("bitrate_bps", &self.bitrate_bps)
            .finish_non_exhaustive()
    }
}

impl HostAudio {
    /// `input` encoded at the default 128 kbit/s.
    pub fn new(input: Box<dyn AudioInput>) -> Self {
        Self {
            input,
            bitrate_bps: DEFAULT_BITRATE,
        }
    }

    /// Another Opus bitrate (32 to 256 kbit/s; checked when the session
    /// starts).
    pub fn with_bitrate(mut self, bitrate_bps: u32) -> Self {
        self.bitrate_bps = bitrate_bps;
        self
    }

    pub fn bitrate_bps(&self) -> u32 {
        self.bitrate_bps
    }

    /// What the viewers are told.
    pub fn config(&self) -> OpusConfig {
        OpusConfig {
            sample_rate: SAMPLE_RATE,
            channels: CHANNELS as u8,
            frame_us: FRAME.as_micros() as u32,
            bitrate_bps: self.bitrate_bps,
        }
    }
}

/// The audio a host session sends: none (and why), or this.
#[derive(Debug)]
pub enum AudioSetup {
    Off(AudioOff),
    On(HostAudio),
}

impl AudioSetup {
    /// A capture's audio: on, unless the capture is silent, then off with
    /// the reason the viewers are told.
    pub fn from_capture(capture: AudioCapture) -> Self {
        match capture.plan() {
            AudioPlan::Silent(reason) => AudioSetup::Off(off_reason(reason)),
            _ => AudioSetup::On(HostAudio::new(Box::new(capture))),
        }
    }

    /// What the viewers are told.
    pub fn config(&self) -> AudioConfig {
        match self {
            AudioSetup::Off(reason) => AudioConfig::Off(*reason),
            AudioSetup::On(audio) => AudioConfig::Opus(audio.config()),
        }
    }
}

/// What the viewers are told for a silent capture.
pub fn off_reason(reason: &SilentReason) -> AudioOff {
    match reason {
        SilentReason::UnknownWindowOwner
        | SilentReason::ApplicationIsQuiet
        | SilentReason::NeedsNewerWindows => AudioOff::WindowAudioUnavailable,
        SilentReason::NoSink => AudioOff::NoDevice,
        SilentReason::Unsupported => AudioOff::NotSupported,
        SilentReason::PipeWire(_) | SilentReason::Wasapi(_) => AudioOff::Failed,
    }
}

/// Counters of the host's audio since the session started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostAudioStats {
    /// Chunks taken from the capture.
    pub chunks: u64,
    /// Stereo samples in them.
    pub samples: u64,
    /// Opus packets handed to the network.
    pub packets: u64,
    /// Silent packets (DTX) not sent.
    pub silent: u64,
    /// Packets dropped because the network side was behind.
    pub queue_drops: u64,
    pub encode_errors: u64,
    /// Time spent encoding, in total.
    pub encode_time: Duration,
    /// Bytes of the packets handed to the network.
    pub bytes: u64,
}

/// The audio thread of a host session.
pub(crate) struct HostAudioThread {
    stop: Arc<AtomicBool>,
    stats: Arc<Mutex<HostAudioStats>>,
    handle: Option<JoinHandle<()>>,
}

impl HostAudioThread {
    /// Starts encoding `audio` and sending its packets to `out`.
    pub(crate) fn spawn(
        audio: HostAudio,
        out: async_mpsc::Sender<EncodedAudio>,
    ) -> Result<Self, AudioThreadError> {
        let encoder = OpusEncoder::new(audio.bitrate_bps)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Mutex::new(HostAudioStats::default()));
        let handle = {
            let (stop, stats) = (Arc::clone(&stop), Arc::clone(&stats));
            std::thread::Builder::new()
                .name("v6cast-host-audio".into())
                .spawn(move || run(audio.input, encoder, &out, &stop, &stats))?
        };
        Ok(Self {
            stop,
            stats,
            handle: Some(handle),
        })
    }

    pub(crate) fn stats(&self) -> HostAudioStats {
        *self.stats.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Stops the thread and returns its counters.
    pub(crate) fn stop(mut self) -> HostAudioStats {
        self.shut_down();
        self.stats()
    }

    fn shut_down(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for HostAudioThread {
    fn drop(&mut self) {
        self.shut_down();
    }
}

/// Why the audio thread did not start.
#[derive(Debug, thiserror::Error)]
pub enum AudioThreadError {
    #[error("{0}")]
    Codec(#[from] AudioCodecError),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

fn run(
    mut input: Box<dyn AudioInput>,
    mut encoder: OpusEncoder,
    out: &async_mpsc::Sender<EncodedAudio>,
    stop: &AtomicBool,
    stats: &Mutex<HostAudioStats>,
) {
    while !stop.load(Ordering::SeqCst) {
        let Some(chunk) = input.recv_timeout(POLL) else {
            continue;
        };
        let started = Instant::now();
        let packets = encoder.push(&chunk.samples, chunk.timestamp_us);
        let took = started.elapsed();
        let mut s = stats.lock().unwrap_or_else(|p| p.into_inner());
        s.chunks += 1;
        s.samples += (chunk.samples.len() / CHANNELS as usize) as u64;
        s.encode_time += took;
        let packets = match packets {
            Ok(packets) => packets,
            Err(e) => {
                s.encode_errors += 1;
                tracing::debug!("audio not encoded: {e}");
                continue;
            }
        };
        for packet in packets {
            if packet.silent {
                s.silent += 1;
                continue;
            }
            let len = packet.data.len() as u64;
            match out.try_send(packet) {
                Ok(()) => {
                    s.packets += 1;
                    s.bytes += len;
                }
                Err(async_mpsc::error::TrySendError::Full(_)) => s.queue_drops += 1,
                // The session is stopping.
                Err(async_mpsc::error::TrySendError::Closed(_)) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_for(rx: &mut async_mpsc::Receiver<EncodedAudio>, n: usize) -> Vec<EncodedAudio> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got = Vec::new();
        while got.len() < n && Instant::now() < deadline {
            match rx.try_recv() {
                Ok(p) => got.push(p),
                Err(_) => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        got
    }

    #[test]
    fn a_tone_goes_out_as_10_ms_packets_on_the_capture_clock() {
        let (tx, mut rx) = async_mpsc::channel(256);
        let audio = HostAudio::new(Box::new(ScriptedAudio::tone(0.5, 1_000_000)));
        let thread = HostAudioThread::spawn(audio, tx).unwrap();
        let packets = wait_for(&mut rx, 50);
        let stats = thread.stop();
        assert_eq!(packets.len(), 50);
        for (i, p) in packets.iter().enumerate() {
            assert_eq!(p.timestamp_us, 1_000_000 + i as u64 * 10_000);
            assert!(!p.silent && p.data.len() > 2);
        }
        assert_eq!(
            (stats.chunks, stats.samples, stats.packets),
            (50, 24_000, 50)
        );
        assert_eq!(
            (stats.silent, stats.queue_drops, stats.encode_errors),
            (0, 0, 0)
        );
    }

    #[test]
    fn silence_is_not_sent() {
        let (tx, mut rx) = async_mpsc::channel(256);
        let silence = (0..100).map(|c| AudioChunk {
            source: 0,
            samples: vec![0.0; 960],
            timestamp_us: c * 10_000,
        });
        let audio = HostAudio::new(Box::new(ScriptedAudio::new(silence)));
        let thread = HostAudioThread::spawn(audio, tx).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while thread.stats().chunks < 100 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        let stats = thread.stop();
        let mut sent = 0;
        while rx.try_recv().is_ok() {
            sent += 1;
        }
        assert_eq!(stats.packets, sent);
        assert_eq!(stats.packets + stats.silent, 100);
        // Opus starts DTX after about 200 ms of silence.
        assert!(stats.silent >= 70, "{stats:?}");
    }

    #[test]
    fn a_full_network_queue_drops_packets_without_stalling() {
        let (tx, mut rx) = async_mpsc::channel(4);
        let audio = HostAudio::new(Box::new(ScriptedAudio::tone(0.3, 0)));
        let thread = HostAudioThread::spawn(audio, tx).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while thread.stats().chunks < 30 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        let stats = thread.stop();
        assert_eq!((stats.packets, stats.queue_drops), (4, 26));
        assert_eq!(wait_for(&mut rx, 4).len(), 4);
    }

    #[test]
    fn a_bad_bitrate_does_not_start() {
        let (tx, _rx) = async_mpsc::channel(4);
        let audio = HostAudio::new(Box::new(ScriptedAudio::default())).with_bitrate(1_000);
        assert!(matches!(
            HostAudioThread::spawn(audio, tx),
            Err(AudioThreadError::Codec(_))
        ));
    }

    #[test]
    fn a_silent_capture_tells_the_viewers_why() {
        let cases = [
            (
                SilentReason::NeedsNewerWindows,
                AudioOff::WindowAudioUnavailable,
            ),
            (
                SilentReason::UnknownWindowOwner,
                AudioOff::WindowAudioUnavailable,
            ),
            (
                SilentReason::ApplicationIsQuiet,
                AudioOff::WindowAudioUnavailable,
            ),
            (SilentReason::NoSink, AudioOff::NoDevice),
            (SilentReason::Unsupported, AudioOff::NotSupported),
            (SilentReason::Wasapi("x".into()), AudioOff::Failed),
            (SilentReason::PipeWire("x".into()), AudioOff::Failed),
        ];
        for (reason, off) in cases {
            assert_eq!(off_reason(&reason), off, "{reason:?}");
        }
    }

    #[test]
    fn the_viewers_are_told_the_stream_or_why_there_is_none() {
        let on = AudioSetup::On(HostAudio::new(Box::new(ScriptedAudio::default())));
        assert_eq!(
            on.config(),
            AudioConfig::Opus(OpusConfig {
                sample_rate: 48_000,
                channels: 2,
                frame_us: 10_000,
                bitrate_bps: 128_000,
            })
        );
        assert_eq!(
            AudioSetup::Off(AudioOff::Disabled).config(),
            AudioConfig::Off(AudioOff::Disabled)
        );
    }
}
