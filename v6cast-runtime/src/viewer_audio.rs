//! The viewer's audio: a jitter buffer, Opus decoding with loss concealment,
//! and a slow rate correction, pulled by the output device.
//!
//! ```text
//! network task -> JitterBuffer::push      (Opus packets by timestamp)
//! device thread -> Playout::fill -> JitterBuffer::next -> decode / conceal
//!                                -> resample by +-0.2 % at most -> device
//! ```
//!
//! * **Delay.** Playing starts when [`ViewerSettings::audio_delay`] of audio
//!   (40 ms by default) is buffered, which absorbs the network's jitter.
//!   When the buffer runs dry (a stall, or the host stopped sending because
//!   the sound went silent, DTX), silence plays and it fills to the delay
//!   again before playing on: a rebuffer.
//! * **Loss.** A missing packet with later ones waiting is concealed by
//!   Opus (it continues the sound and fades it out); more than
//!   [`MAX_CONCEAL`] missing in a row are skipped over instead. Packets that
//!   come after their turn are dropped.
//! * **Drift.** The host's and the viewer's sound cards do not run at
//!   exactly the same rate, so the buffer slowly fills or drains. The
//!   smoothed buffer level steers the playback rate by up to
//!   [`MAX_RATE_PPM`] (inaudible), keeping the delay where it started. A
//!   burst that fills it far beyond the delay (after a stall) is cut back at
//!   once.
//! * **Mute** plays silence but keeps everything else running, so unmuting
//!   is instant and in time.
//!
//! The audio is not synchronised to the pictures: pictures are shown as soon
//! as they are decoded, so the sound comes about the audio delay plus the
//! device's own buffer (some 50 to 70 ms) after them.
//!
//! [`ViewerSettings::audio_delay`]: crate::ViewerSettings::audio_delay

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use v6cast_media::audio::opus::{OpusDecoder, FRAME_SAMPLES};
use v6cast_media::audio::playback::{AudioPlayer, PlayoutSource};
use v6cast_media::audio::{CHANNELS, SAMPLE_RATE};
use v6cast_protocol::OpusConfig;

/// Audio buffered before playing, by default.
pub const DEFAULT_AUDIO_DELAY: Duration = Duration::from_millis(40);
/// Missing frames concealed in a row before skipping to the next packet.
pub const MAX_CONCEAL: u64 = 5;
/// Largest playback rate correction, in parts per million.
pub const MAX_RATE_PPM: f64 = 2000.0;
/// Frames above the delay at which the oldest are dropped back to it.
const OVERFLOW_FRAMES: usize = 20;
/// Weight of each new level sample in the smoothed level (about 1 s).
const LEVEL_SMOOTHING: f64 = 0.01;
/// Frames of slack around the delay before the rate is corrected.
const DEADBAND_FRAMES: f64 = 1.0;
/// Rate correction per frame of level beyond the dead band.
const PPM_PER_FRAME: f64 = 1000.0;

const FRAME_US: u64 = 10_000;
const HALF_FRAME_US: u64 = FRAME_US / 2;
const STEREO: usize = CHANNELS as usize;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether the viewer can play this stream: 48 kHz stereo in 10 ms frames,
/// as the host sends it.
pub fn playable(config: &OpusConfig) -> Result<(), String> {
    if config.sample_rate != SAMPLE_RATE
        || u32::from(config.channels) != CHANNELS
        || u64::from(config.frame_us) != FRAME_US
    {
        return Err(format!(
            "the host's audio format is not supported ({} Hz, {} channels, {} us frames)",
            config.sample_rate, config.channels, config.frame_us
        ));
    }
    Ok(())
}

/// Counters of the viewer's audio.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioPlayStats {
    /// Packets received.
    pub packets: u64,
    /// Frames decoded and played.
    pub played: u64,
    /// Lost frames concealed.
    pub concealed: u64,
    /// Lost frames skipped over (more than [`MAX_CONCEAL`] in a row).
    pub skipped: u64,
    /// Frames of silence played while the buffer filled.
    pub silent: u64,
    /// Times the buffer ran dry and filled again (stalls and silent
    /// pauses of the host's sound).
    pub rebuffers: u64,
    /// Packets that came after their turn.
    pub late: u64,
    pub duplicates: u64,
    /// Packets dropped to cut an overfull buffer back to the delay.
    pub overflow_drops: u64,
    pub decode_errors: u64,
    /// Smoothed audio waiting in the buffer.
    pub level_ms: u32,
    /// Current playback rate correction (positive: faster).
    pub rate_ppm: i32,
}

/// What to play for the next 10 ms frame ([`JitterBuffer::next_frame`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    Packet(Vec<u8>),
    /// A frame is missing and later ones wait: conceal it.
    Conceal,
    /// Nothing to play yet (filling, or run dry).
    Silence,
}

/// Opus packets ordered by timestamp, played after a fixed delay.
#[derive(Debug)]
pub struct JitterBuffer {
    /// Frames buffered before playing.
    target: usize,
    packets: BTreeMap<u64, Vec<u8>>,
    /// Timestamp of the next frame to play; `None` while filling.
    next_ts: Option<u64>,
    stats: AudioPlayStats,
}

impl JitterBuffer {
    /// A buffer that holds `delay` of audio (at least one frame) before
    /// playing.
    pub fn new(delay: Duration) -> Self {
        let frames = delay.as_micros().div_ceil(u128::from(FRAME_US)).max(1);
        Self {
            target: usize::try_from(frames).unwrap_or(usize::MAX),
            packets: BTreeMap::new(),
            next_ts: None,
            stats: AudioPlayStats::default(),
        }
    }

    /// Frames buffered before playing.
    pub fn target(&self) -> usize {
        self.target
    }

    /// Packets waiting.
    pub fn level(&self) -> usize {
        self.packets.len()
    }

    /// Whether frames are being played (not filling).
    pub fn playing(&self) -> bool {
        self.next_ts.is_some()
    }

    pub fn stats(&self) -> AudioPlayStats {
        self.stats
    }

    /// Adds a packet stamped `timestamp_us` (its first sample, host clock).
    pub fn push(&mut self, timestamp_us: u64, data: Vec<u8>) {
        self.stats.packets += 1;
        if self
            .next_ts
            .is_some_and(|next| timestamp_us + HALF_FRAME_US < next)
        {
            self.stats.late += 1;
            return;
        }
        if self.packets.insert(timestamp_us, data).is_some() {
            self.stats.duplicates += 1;
        }
        if self.packets.len() > self.target + OVERFLOW_FRAMES {
            let excess = self.packets.len() - self.target;
            for _ in 0..excess {
                self.packets.pop_first();
            }
            self.stats.overflow_drops += excess as u64;
            if self.next_ts.is_some() {
                self.next_ts = self.packets.keys().next().copied();
            }
        }
    }

    /// The next 10 ms frame.
    pub fn next_frame(&mut self) -> Next {
        let next = match self.next_ts {
            Some(next) => next,
            None => match self.packets.keys().next() {
                Some(&first) if self.packets.len() >= self.target => first,
                _ => {
                    self.stats.silent += 1;
                    return Next::Silence;
                }
            },
        };
        // A packet within half a frame of the slot is the slot's: the
        // host's timeline can shift by a few samples after a gap.
        let slot = next.saturating_sub(HALF_FRAME_US);
        while let Some((&ts, _)) = self.packets.first_key_value() {
            if ts >= slot {
                break;
            }
            self.packets.pop_first();
            self.stats.late += 1;
        }
        let Some(&ts) = self.packets.keys().next() else {
            self.next_ts = None;
            self.stats.rebuffers += 1;
            self.stats.silent += 1;
            return Next::Silence;
        };
        if ts < next + HALF_FRAME_US {
            return self.take(ts);
        }
        let missing = (ts - next + HALF_FRAME_US) / FRAME_US;
        if missing > MAX_CONCEAL {
            self.stats.skipped += missing;
            return self.take(ts);
        }
        self.stats.concealed += 1;
        self.next_ts = Some(next + FRAME_US);
        Next::Conceal
    }

    fn take(&mut self, ts: u64) -> Next {
        let data = self.packets.remove(&ts).unwrap_or_default();
        self.next_ts = Some(ts + FRAME_US);
        self.stats.played += 1;
        Next::Packet(data)
    }
}

/// What the network task and the device thread share.
#[derive(Debug)]
pub struct AudioQueue {
    buffer: Mutex<JitterBuffer>,
    muted: Arc<AtomicBool>,
}

impl AudioQueue {
    pub fn new(delay: Duration, muted: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            buffer: Mutex::new(JitterBuffer::new(delay)),
            muted,
        })
    }

    pub fn push(&self, timestamp_us: u64, data: Vec<u8>) {
        lock(&self.buffer).push(timestamp_us, data);
    }

    pub fn stats(&self) -> AudioPlayStats {
        lock(&self.buffer).stats()
    }
}

/// Plays an [`AudioQueue`]: decodes, conceals and resamples on the device's
/// thread.
pub struct Playout {
    queue: Arc<AudioQueue>,
    decoder: OpusDecoder,
    /// Decoded interleaved stereo not yet played.
    pending: Vec<f32>,
    /// Read position in `pending`, in frames (fractional while resampling).
    pos: f64,
    /// Smoothed buffer level, in frames.
    level: f64,
    ppm: f64,
}

impl Playout {
    pub fn new(queue: Arc<AudioQueue>, decoder: OpusDecoder) -> Self {
        Self {
            queue,
            decoder,
            pending: Vec::new(),
            pos: 0.0,
            level: 0.0,
            ppm: 0.0,
        }
    }

    fn pending_frames(&self) -> usize {
        self.pending.len() / STEREO
    }

    /// Decodes (or conceals) the next frame into `pending` and updates the
    /// rate correction.
    fn pull(&mut self) {
        let (next, level, target, playing) = {
            let mut buffer = lock(&self.queue.buffer);
            let next = buffer.next_frame();
            (next, buffer.level(), buffer.target(), buffer.playing())
        };
        let samples = match next {
            Next::Packet(data) => match self.decoder.decode(&data) {
                Ok(samples) => samples,
                Err(e) => {
                    tracing::debug!("audio packet not decoded: {e}");
                    lock(&self.queue.buffer).stats.decode_errors += 1;
                    self.conceal()
                }
            },
            Next::Conceal => self.conceal(),
            Next::Silence => Vec::new(),
        };
        if samples.is_empty() {
            self.pending
                .resize(self.pending.len() + FRAME_SAMPLES * STEREO, 0.0);
        } else {
            self.pending.extend_from_slice(&samples);
        }
        self.steer(level, target, playing);
    }

    fn conceal(&mut self) -> Vec<f32> {
        self.decoder.conceal().unwrap_or_default()
    }

    /// Follows the buffer level and sets the rate correction from it.
    fn steer(&mut self, level: usize, target: usize, playing: bool) {
        // Right after a frame is taken, a buffer at its delay holds one
        // frame less than the delay.
        let center = target as f64 - 1.0;
        if !playing {
            self.level = center;
            self.ppm = 0.0;
        } else {
            self.level += (level as f64 - self.level) * LEVEL_SMOOTHING;
            let error = self.level - center;
            self.ppm = if error.abs() <= DEADBAND_FRAMES {
                0.0
            } else {
                ((error - DEADBAND_FRAMES * error.signum()) * PPM_PER_FRAME)
                    .clamp(-MAX_RATE_PPM, MAX_RATE_PPM)
            };
        }
        let mut buffer = lock(&self.queue.buffer);
        buffer.stats.level_ms = (self.level.max(0.0) * 10.0).round() as u32;
        buffer.stats.rate_ppm = self.ppm.round() as i32;
    }
}

impl PlayoutSource for Playout {
    fn fill(&mut self, out: &mut [f32]) {
        let step = 1.0 + self.ppm * 1e-6;
        for frame in out.as_chunks_mut::<STEREO>().0 {
            let k = self.pos as usize;
            while k + 1 >= self.pending_frames() {
                self.pull();
            }
            let f = (self.pos - k as f64) as f32;
            let (a, b) = (k * STEREO, (k + 1) * STEREO);
            let (x, y) = (&self.pending[a..a + STEREO], &self.pending[b..b + STEREO]);
            for ((out, x), y) in frame.iter_mut().zip(x).zip(y) {
                *out = x + (y - x) * f;
            }
            self.pos += step;
        }
        let used = self.pos as usize;
        self.pending.drain(..used * STEREO);
        self.pos -= used as f64;
        if self.queue.muted.load(Ordering::Relaxed) {
            out.fill(0.0);
        }
    }
}

/// A started output; dropping `handle` stops it.
pub struct OutputGuard {
    /// What plays the audio (`PipeWire`, `WASAPI`).
    pub backend: String,
    pub handle: Box<dyn Any + Send>,
}

/// Where the viewer's audio goes.
pub trait AudioOutput: Send {
    /// Starts pulling from `source`.
    fn start(&mut self, source: Box<dyn PlayoutSource>) -> Result<OutputGuard, String>;
}

/// The default output device ([`AudioPlayer`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct DeviceOutput;

impl AudioOutput for DeviceOutput {
    fn start(&mut self, source: Box<dyn PlayoutSource>) -> Result<OutputGuard, String> {
        let player = AudioPlayer::start(source).map_err(|e| e.to_string())?;
        Ok(OutputGuard {
            backend: player.backend().to_string(),
            handle: Box::new(player),
        })
    }
}

/// An output pulled by hand, for tests and programs without a device.
#[derive(Clone, Default)]
pub struct ManualOutput {
    source: Arc<Mutex<Option<Box<dyn PlayoutSource>>>>,
}

impl std::fmt::Debug for ManualOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManualOutput")
            .field("started", &lock(&self.source).is_some())
            .finish()
    }
}

impl ManualOutput {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a source was started.
    pub fn started(&self) -> bool {
        lock(&self.source).is_some()
    }

    /// The next `frames` stereo frames, or `None` before the start.
    pub fn pull(&self, frames: usize) -> Option<Vec<f32>> {
        let mut source = lock(&self.source);
        let source = source.as_mut()?;
        let mut out = vec![0.0; frames * STEREO];
        source.fill(&mut out);
        Some(out)
    }
}

impl AudioOutput for ManualOutput {
    fn start(&mut self, source: Box<dyn PlayoutSource>) -> Result<OutputGuard, String> {
        *lock(&self.source) = Some(source);
        Ok(OutputGuard {
            backend: "manual".into(),
            handle: Box::new(()),
        })
    }
}

#[cfg(test)]
mod tests {
    use v6cast_media::audio::opus::OpusEncoder;

    use super::*;

    fn buffer() -> JitterBuffer {
        JitterBuffer::new(DEFAULT_AUDIO_DELAY)
    }

    fn ts(frame: u64) -> u64 {
        1_000_000 + frame * FRAME_US
    }

    fn p(frame: u64) -> Vec<u8> {
        vec![frame as u8; 3]
    }

    #[test]
    fn it_waits_for_the_delay_then_plays_in_order() {
        let mut b = buffer();
        assert_eq!(b.target(), 4);
        for f in [1, 0, 2] {
            b.push(ts(f), p(f));
            assert_eq!(b.next_frame(), Next::Silence, "still filling");
        }
        b.push(ts(3), p(3));
        for f in 0..4 {
            assert_eq!(b.next_frame(), Next::Packet(p(f)));
        }
        let s = b.stats();
        assert_eq!((s.packets, s.played, s.silent, s.rebuffers), (4, 4, 3, 0));
    }

    #[test]
    fn a_lost_frame_is_concealed_and_a_long_gap_skipped() {
        let mut b = buffer();
        for f in [0, 1, 2, 3, 5, 6] {
            b.push(ts(f), p(f));
        }
        for f in 0..4 {
            assert_eq!(b.next_frame(), Next::Packet(p(f)));
        }
        assert_eq!(b.next_frame(), Next::Conceal, "frame 4 is lost");
        assert_eq!(b.next_frame(), Next::Packet(p(5)));
        assert_eq!(b.next_frame(), Next::Packet(p(6)));
        // Frames 7 to 16 never come: a pause longer than MAX_CONCEAL.
        b.push(ts(17), p(17));
        assert_eq!(b.next_frame(), Next::Packet(p(17)));
        let s = b.stats();
        assert_eq!((s.concealed, s.skipped), (1, 10));
    }

    #[test]
    fn a_late_packet_is_dropped_and_a_duplicate_counted() {
        let mut b = buffer();
        for f in 0..6 {
            b.push(ts(f), p(f));
        }
        b.push(ts(5), p(5));
        b.next_frame();
        b.next_frame();
        b.push(ts(0), p(0));
        let s = b.stats();
        assert_eq!((s.late, s.duplicates), (1, 1));
        assert_eq!(b.next_frame(), Next::Packet(p(2)));
    }

    #[test]
    fn running_dry_plays_silence_and_fills_again() {
        let mut b = buffer();
        for f in 0..4 {
            b.push(ts(f), p(f));
        }
        for _ in 0..4 {
            b.next_frame();
        }
        assert_eq!(b.next_frame(), Next::Silence);
        assert!(!b.playing());
        // The host's sound comes back after a silent pause (DTX).
        for f in 50..53 {
            b.push(ts(f), p(f));
            assert_eq!(b.next_frame(), Next::Silence);
        }
        b.push(ts(53), p(53));
        assert_eq!(b.next_frame(), Next::Packet(p(50)));
        assert_eq!(b.stats().rebuffers, 1);
    }

    #[test]
    fn a_timeline_shifted_by_a_few_samples_is_followed() {
        let mut b = buffer();
        for f in 0..4 {
            b.push(ts(f), p(f));
        }
        // After a gap the host restarted its timeline 2 ms off.
        b.push(ts(4) + 2_000, p(4));
        b.push(ts(5) + 2_000, p(5));
        for f in 0..6 {
            assert_eq!(b.next_frame(), Next::Packet(p(f)));
        }
        assert_eq!(b.stats().concealed, 0);
    }

    #[test]
    fn a_burst_after_a_stall_is_cut_back_to_the_delay() {
        let mut b = buffer();
        for f in 0..4 {
            b.push(ts(f), p(f));
        }
        b.next_frame();
        // A stall, then 22 frames at once: frames 1 to 25 wait, over the
        // limit of 24, so the oldest go until the delay (4) is left.
        for f in 4..26 {
            b.push(ts(f), p(f));
        }
        assert_eq!(b.level(), b.target());
        assert_eq!(b.stats().overflow_drops, 21);
        assert_eq!(b.next_frame(), Next::Packet(p(22)));
    }

    /// Opus packets of a 440 Hz tone, stamped from `start_us`.
    fn tone_packets(frames: usize, start_us: u64) -> Vec<(u64, Vec<u8>)> {
        let mut encoder = OpusEncoder::new(128_000).unwrap();
        let samples: Vec<f32> = (0..frames * FRAME_SAMPLES)
            .flat_map(|i| {
                let v = 0.5 * (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin();
                [v, v]
            })
            .collect();
        encoder
            .push(&samples, start_us)
            .unwrap()
            .into_iter()
            .map(|p| (p.timestamp_us, p.data))
            .collect()
    }

    fn playout(muted: bool) -> (Arc<AudioQueue>, ManualOutput) {
        let queue = AudioQueue::new(DEFAULT_AUDIO_DELAY, Arc::new(AtomicBool::new(muted)));
        let mut output = ManualOutput::new();
        let source = Playout::new(Arc::clone(&queue), OpusDecoder::new().unwrap());
        output.start(Box::new(source)).unwrap();
        (queue, output)
    }

    fn peak(samples: &[f32]) -> f32 {
        samples.iter().fold(0.0, |p, s| p.max(s.abs()))
    }

    #[test]
    fn packets_play_as_sound_after_the_delay() {
        let (queue, output) = playout(false);
        let packets = tone_packets(100, 0);
        // Before anything: silence, in whatever sizes the device asks.
        assert_eq!(peak(&output.pull(333).unwrap()), 0.0);
        let mut out = Vec::new();
        // One packet per 10 ms pulled, as the network delivers them.
        for (i, (ts, data)) in packets.iter().enumerate() {
            queue.push(*ts, data.clone());
            if i >= 4 {
                out.extend(output.pull(480).unwrap());
            }
        }
        assert!(peak(&out) > 0.3, "the tone plays: peak {}", peak(&out));
        let s = queue.stats();
        assert!(s.played >= 90, "{s:?}");
        assert_eq!(
            (s.concealed, s.decode_errors, s.rebuffers, s.overflow_drops),
            (0, 0, 0, 0),
            "{s:?}"
        );
    }

    #[test]
    fn muted_plays_silence_but_keeps_going() {
        let (queue, output) = playout(true);
        for (ts, data) in tone_packets(20, 0) {
            queue.push(ts, data);
        }
        let out = output.pull(4800).unwrap();
        assert_eq!(peak(&out), 0.0);
        assert!(queue.stats().played >= 10);
        queue.muted.store(false, Ordering::Relaxed);
        assert!(peak(&output.pull(2000).unwrap()) > 0.0);
    }

    #[test]
    fn a_buffer_that_keeps_growing_speeds_playback_up() {
        let (queue, output) = playout(false);
        let packets = tone_packets(600, 0);
        let mut sent = 0;
        // 0.5 % more audio arrives than plays: 201 packets per 200 played,
        // far more drift than real clocks show.
        while sent + 3 < packets.len() {
            let want = 4 + (queue.stats().played as usize * 201) / 200;
            while sent < want.min(packets.len()) {
                let (ts, data) = &packets[sent];
                queue.push(*ts, data.clone());
                sent += 1;
            }
            output.pull(480);
        }
        let s = queue.stats();
        assert!(s.rate_ppm > 0, "speeds up: {s:?}");
        assert!(s.rate_ppm <= MAX_RATE_PPM as i32);
        assert_eq!(s.overflow_drops, 0, "{s:?}");
    }

    #[test]
    fn the_format_must_be_the_hosts() {
        let good = OpusConfig {
            sample_rate: 48_000,
            channels: 2,
            frame_us: 10_000,
            bitrate_bps: 128_000,
        };
        assert!(playable(&good).is_ok());
        assert!(playable(&OpusConfig {
            frame_us: 20_000,
            ..good
        })
        .is_err());
        assert!(playable(&OpusConfig {
            channels: 1,
            ..good
        })
        .is_err());
    }
}
