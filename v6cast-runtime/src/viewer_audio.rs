//! The viewer's audio: a jitter buffer, Opus decoding with loss concealment,
//! and a slow rate correction, pulled by the output device.
//!
//! ```text
//! network task -> JitterBuffer::push      (Opus packets by timestamp)
//! device thread -> Playout::fill -> JitterBuffer::next_frame -> decode / conceal
//!                                -> resample by +-0.2 % at most -> device
//! ```
//!
//! * **Delay.** Playing starts when [`ViewerSettings::audio_delay`] of audio
//!   (40 ms by default) is buffered, which absorbs the network's jitter.
//!   When the buffer runs dry (a stall, or the host stopped sending because
//!   the sound went silent, DTX), silence plays and it fills to the delay
//!   again before playing on: a rebuffer. Only the newest delay's worth of
//!   audio counts while filling: older packets are dropped as stale. In a
//!   silent pause the host still sends an isolated comfort-noise packet
//!   about every 400 ms; counted together they would start the playback
//!   on audio over a second old.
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
//! device's own buffer after them. The playout records which host timestamp
//! is heard when ([`HeardAudio`], the device's delay included when the
//! backend reports it), so a viewer can measure that offset against the
//! pictures it shows, both being stamped on the host's one media clock.
//!
//! [`ViewerSettings::audio_delay`]: crate::ViewerSettings::audio_delay

use std::any::Any;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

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

/// How old a [`HeardAudio`] can be and still describe what plays: the
/// device asks for samples every 10 to 20 ms.
const HEARD_FRESH: Duration = Duration::from_millis(100);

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
    /// Packets dropped while filling, older than the newest delay's worth
    /// of audio (comfort noise of a silent pause, or packets that piled up
    /// before playing started).
    pub stale: u64,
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
    /// Timestamp of the frame last handed out; `None` for silence.
    current: Option<u64>,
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
            current: None,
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

    /// Host timestamp of the frame [`next_frame`](Self::next_frame) last
    /// handed out (also a concealed one); `None` after silence.
    pub fn current(&self) -> Option<u64> {
        self.current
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
        self.current = None;
        let next = match self.next_ts {
            Some(next) => next,
            None => match self.fill_start() {
                Some(first) => first,
                None => {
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
        self.current = Some(next);
        self.next_ts = Some(next + FRAME_US);
        Next::Conceal
    }

    /// While filling: drops the packets older than the delay before the
    /// newest one, and gives the first frame to play once the rest span the
    /// delay (missing frames in between are concealed).
    fn fill_start(&mut self) -> Option<u64> {
        let &newest = self.packets.keys().next_back()?;
        // From the first frame to the start of the newest one.
        let span = (self.target as u64 - 1) * FRAME_US;
        let oldest = newest.saturating_sub(span + HALF_FRAME_US);
        while self
            .packets
            .first_key_value()
            .is_some_and(|(&ts, _)| ts < oldest)
        {
            self.packets.pop_first();
            self.stats.stale += 1;
        }
        let &first = self.packets.keys().next()?;
        (newest - first + HALF_FRAME_US >= span).then_some(first)
    }

    fn take(&mut self, ts: u64) -> Next {
        let data = self.packets.remove(&ts).unwrap_or_default();
        self.next_ts = Some(ts + FRAME_US);
        self.current = Some(ts);
        self.stats.played += 1;
        Next::Packet(data)
    }
}

/// Which audio is heard when: the sample stamped `timestamp_us` (host
/// clock) comes out of the speakers at `at` (viewer clock), as the device
/// reported its delay. Muted audio counts as heard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeardAudio {
    pub timestamp_us: u64,
    pub at: Instant,
    /// When the playout wrote that sample.
    pub recorded_at: Instant,
}

impl HeardAudio {
    /// The host timestamp heard at `when`, playing on at the normal rate.
    pub fn timestamp_at(&self, when: Instant) -> i64 {
        self.timestamp_us as i64 + signed_us(when, self.at)
    }

    /// How far the sound lags a picture stamped `picture_us` that is shown
    /// at `shown_at`, in microseconds: positive when the sound comes after
    /// the picture, negative when before.
    pub fn lag_us(&self, picture_us: u64, shown_at: Instant) -> i64 {
        picture_us as i64 - self.timestamp_at(shown_at)
    }
}

/// `a - b` in microseconds, negative when `a` is earlier.
fn signed_us(a: Instant, b: Instant) -> i64 {
    match a.checked_duration_since(b) {
        Some(d) => d.as_micros() as i64,
        None => -(b.duration_since(a).as_micros() as i64),
    }
}

/// How loud the viewer plays: muted or not, and a gain from 0 to 1. The
/// viewer's controls write it, the device thread reads it on every pull.
#[derive(Debug)]
pub struct Volume {
    muted: AtomicBool,
    /// The gain's `f32` bits.
    gain: AtomicU32,
}

impl Volume {
    /// Full gain, muted or not.
    pub fn new(muted: bool) -> Arc<Self> {
        Arc::new(Self {
            muted: AtomicBool::new(muted),
            gain: AtomicU32::new(1.0f32.to_bits()),
        })
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// The gain, from 0 (silent) to 1 (as the host sends it).
    pub fn gain(&self) -> f32 {
        f32::from_bits(self.gain.load(Ordering::Relaxed))
    }

    /// Sets the gain, kept between 0 and 1 (a NaN counts as 1).
    pub fn set_gain(&self, gain: f32) {
        let gain = if gain.is_nan() {
            1.0
        } else {
            gain.clamp(0.0, 1.0)
        };
        self.gain.store(gain.to_bits(), Ordering::Relaxed);
    }

    /// Applies the volume to samples about to be played.
    fn apply(&self, out: &mut [f32]) {
        if self.muted() {
            out.fill(0.0);
            return;
        }
        let gain = self.gain();
        if gain < 1.0 {
            out.iter_mut().for_each(|s| *s *= gain);
        }
    }
}

/// What the network task and the device thread share.
#[derive(Debug)]
pub struct AudioQueue {
    buffer: Mutex<JitterBuffer>,
    volume: Arc<Volume>,
    heard: Mutex<Option<HeardAudio>>,
}

impl AudioQueue {
    pub fn new(delay: Duration, volume: Arc<Volume>) -> Arc<Self> {
        Arc::new(Self {
            buffer: Mutex::new(JitterBuffer::new(delay)),
            volume,
            heard: Mutex::new(None),
        })
    }

    pub fn push(&self, timestamp_us: u64, data: Vec<u8>) {
        lock(&self.buffer).push(timestamp_us, data);
    }

    pub fn stats(&self) -> AudioPlayStats {
        lock(&self.buffer).stats()
    }

    /// What plays now, when the output pulled sound (not silence) in the
    /// last 100 ms.
    pub fn heard(&self) -> Option<HeardAudio> {
        let heard = (*lock(&self.heard))?;
        (heard.recorded_at.elapsed() <= HEARD_FRESH).then_some(heard)
    }
}

/// Plays an [`AudioQueue`]: decodes, conceals and resamples on the device's
/// thread.
pub struct Playout {
    queue: Arc<AudioQueue>,
    decoder: OpusDecoder,
    /// Decoded interleaved stereo not yet played, 10 ms segments in a row.
    pending: Vec<f32>,
    /// Host timestamp of each segment in `pending` (`None`: silence); the
    /// first may be partly played already.
    segments: VecDeque<Option<u64>>,
    /// Frames of the first segment already played and drained.
    drained: usize,
    /// Read position in `pending`, in frames (fractional while resampling).
    pos: f64,
    /// Until the next fill is heard, as the output last said.
    delay: Duration,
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
            segments: VecDeque::new(),
            drained: 0,
            pos: 0.0,
            delay: Duration::ZERO,
            level: 0.0,
            ppm: 0.0,
        }
    }

    fn pending_frames(&self) -> usize {
        self.pending.len() / STEREO
    }

    /// Host timestamp of the sample at read position `pos`, when it is not
    /// silence.
    fn timestamp_at(&self, pos: f64) -> Option<u64> {
        let frames = self.drained as f64 + pos;
        let segment = frames as usize / FRAME_SAMPLES;
        let into = frames - (segment * FRAME_SAMPLES) as f64;
        let start = (*self.segments.get(segment)?)?;
        Some(start + (into * 1e6 / f64::from(SAMPLE_RATE)) as u64)
    }

    /// Decodes (or conceals) the next frame into `pending` and updates the
    /// rate correction.
    fn pull(&mut self) {
        let (next, current, level, target, playing) = {
            let mut buffer = lock(&self.queue.buffer);
            let next = buffer.next_frame();
            (
                next,
                buffer.current(),
                buffer.level(),
                buffer.target(),
                buffer.playing(),
            )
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
        // Exactly one 10 ms segment, whatever came out, so that positions
        // map to timestamps.
        let start = self.pending.len();
        let silent = samples.is_empty();
        self.pending.extend_from_slice(&samples);
        self.pending.resize(start + FRAME_SAMPLES * STEREO, 0.0);
        self.segments.push_back(if silent { None } else { current });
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
        let now = Instant::now();
        let step = 1.0 + self.ppm * 1e-6;
        // The first sample of sound (not silence) and where it is in `out`.
        let mut first = None;
        for (i, frame) in out.as_chunks_mut::<STEREO>().0.iter_mut().enumerate() {
            let k = self.pos as usize;
            while k + 1 >= self.pending_frames() {
                self.pull();
            }
            if first.is_none() {
                first = self.timestamp_at(self.pos).map(|ts| (ts, i));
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
        self.drained += used;
        while self.drained >= FRAME_SAMPLES && !self.segments.is_empty() {
            self.segments.pop_front();
            self.drained -= FRAME_SAMPLES;
        }
        if let Some((timestamp_us, i)) = first {
            let into = Duration::from_secs_f64(i as f64 / f64::from(SAMPLE_RATE));
            *lock(&self.queue.heard) = Some(HeardAudio {
                timestamp_us,
                at: now + self.delay + into,
                recorded_at: now,
            });
        }
        self.queue.volume.apply(out);
    }

    fn heard_after(&mut self, delay: Duration) {
        self.delay = delay;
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
        for f in 0..4 {
            b.push(ts(f), p(f));
        }
        assert_eq!(b.next_frame(), Next::Packet(p(0)));
        for f in [5, 6] {
            b.push(ts(f), p(f));
        }
        for f in 1..4 {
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
        for f in 0..4 {
            b.push(ts(f), p(f));
        }
        b.next_frame();
        for f in [4, 5, 5] {
            b.push(ts(f), p(f));
        }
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
    fn comfort_noise_of_a_silent_pause_does_not_build_up() {
        let mut b = buffer();
        // The host's sound is silent: an isolated packet every 400 ms.
        for f in [0, 40, 80, 120, 160] {
            b.push(ts(f), p(f));
            assert_eq!(b.next_frame(), Next::Silence, "frame {f}");
        }
        // The sound comes back: it plays from its start, a delay later.
        for f in 200..203 {
            b.push(ts(f), p(f));
            assert_eq!(b.next_frame(), Next::Silence);
        }
        b.push(ts(203), p(203));
        for f in 200..204 {
            assert_eq!(b.next_frame(), Next::Packet(p(f)));
        }
        let s = b.stats();
        assert_eq!((s.stale, s.skipped, s.concealed), (5, 0, 0), "{s:?}");
    }

    #[test]
    fn a_recent_comfort_noise_packet_plays_before_the_sound() {
        let mut b = buffer();
        b.push(ts(0), p(0));
        b.next_frame();
        // The sound comes back 20 ms after it: the packet is within the
        // delay, and the frame between them is concealed.
        for f in 2..4 {
            b.push(ts(f), p(f));
        }
        assert_eq!(b.next_frame(), Next::Packet(p(0)));
        assert_eq!(b.next_frame(), Next::Conceal);
        assert_eq!(b.next_frame(), Next::Packet(p(2)));
        assert_eq!(b.stats().stale, 0);
    }

    #[test]
    fn packets_piled_up_before_playing_are_cut_to_the_delay() {
        let mut b = buffer();
        // The output opened late: 10 frames waited.
        for f in 0..10 {
            b.push(ts(f), p(f));
        }
        for f in 6..10 {
            assert_eq!(b.next_frame(), Next::Packet(p(f)));
        }
        assert_eq!(b.next_frame(), Next::Silence);
        assert_eq!(b.stats().stale, 6);
    }

    #[test]
    fn a_timeline_shifted_by_a_few_samples_is_followed() {
        let mut b = buffer();
        for f in 0..4 {
            b.push(ts(f), p(f));
        }
        assert_eq!(b.next_frame(), Next::Packet(p(0)));
        // After a gap the host restarted its timeline 2 ms off.
        b.push(ts(4) + 2_000, p(4));
        b.push(ts(5) + 2_000, p(5));
        for f in 1..6 {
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
        let queue = AudioQueue::new(DEFAULT_AUDIO_DELAY, Volume::new(muted));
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
        let (mut muted, mut unmuted) = (Vec::new(), Vec::new());
        for (i, (ts, data)) in tone_packets(40, 0).into_iter().enumerate() {
            queue.push(ts, data);
            if i == 20 {
                queue.volume.set_muted(false);
            }
            if i >= 3 {
                let out = output.pull(480).unwrap();
                if i < 20 {
                    muted.extend(out)
                } else {
                    unmuted.extend(out)
                }
            }
        }
        assert_eq!(peak(&muted), 0.0);
        assert!(queue.stats().played >= 30, "{:?}", queue.stats());
        assert!(peak(&unmuted) > 0.0);
    }

    #[test]
    fn the_gain_scales_what_plays() {
        let (queue, output) = playout(false);
        let (mut full, mut half) = (Vec::new(), Vec::new());
        for (i, (ts, data)) in tone_packets(60, 0).into_iter().enumerate() {
            queue.push(ts, data);
            if i == 30 {
                queue.volume.set_gain(0.5);
            }
            if (10..30).contains(&i) {
                full.extend(output.pull(480).unwrap());
            } else if i > 30 {
                half.extend(output.pull(480).unwrap());
            } else if i >= 3 {
                output.pull(480).unwrap();
            }
        }
        let ratio = peak(&half) / peak(&full);
        assert!((ratio - 0.5).abs() < 0.05, "ratio {ratio}");
    }

    #[test]
    fn the_gain_stays_between_zero_and_one() {
        let v = Volume::new(false);
        v.set_gain(1.5);
        assert_eq!(v.gain(), 1.0);
        v.set_gain(-1.0);
        assert_eq!(v.gain(), 0.0);
        v.set_gain(f32::NAN);
        assert_eq!(v.gain(), 1.0);
        let mut samples = [0.5, -0.5];
        v.set_gain(0.0);
        v.apply(&mut samples);
        assert_eq!(samples, [0.0, 0.0]);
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
    fn the_current_timestamp_is_the_frame_handed_out() {
        let mut b = buffer();
        for f in 0..4 {
            b.push(ts(f), p(f));
        }
        assert_eq!(b.current(), None);
        b.next_frame();
        assert_eq!(b.current(), Some(ts(0)));
        b.push(ts(5), p(5));
        for f in 1..4 {
            b.next_frame();
            assert_eq!(b.current(), Some(ts(f)));
        }
        assert_eq!(b.next_frame(), Next::Conceal);
        assert_eq!(b.current(), Some(ts(4)), "a concealed frame has its slot");
        b.next_frame();
        assert_eq!(b.current(), Some(ts(5)));
        assert_eq!(b.next_frame(), Next::Silence);
        assert_eq!(b.current(), None);
    }

    #[test]
    fn the_playout_records_which_timestamp_is_heard_when() {
        let queue = AudioQueue::new(DEFAULT_AUDIO_DELAY, Volume::new(false));
        let mut playout = Playout::new(Arc::clone(&queue), OpusDecoder::new().unwrap());
        let start = 5_000_000;
        let mut out = vec![0.0; 333 * STEREO];
        // Silence while filling: nothing is heard.
        playout.fill(&mut out);
        assert_eq!(queue.heard(), None);
        for (ts, data) in tone_packets(4, start) {
            queue.push(ts, data);
        }
        playout.heard_after(Duration::from_millis(30));
        let before = Instant::now();
        playout.fill(&mut out);
        let after = Instant::now();
        let heard = queue.heard().expect("sound plays");
        // The rest of the 10 ms of silence (147 frames, 3.06 ms) plays
        // first, then the first packet.
        assert_eq!(heard.timestamp_us, start, "{heard:?}");
        let ahead = Duration::from_micros(30_000 + 3_062);
        assert!(heard.at >= before + ahead && heard.at <= after + ahead + Duration::from_micros(1));
        // Then 186 frames into the first packet, and 39 into the second.
        playout.fill(&mut out);
        assert_eq!(queue.heard().unwrap().timestamp_us, start + 3_875);
        playout.fill(&mut out);
        assert_eq!(queue.heard().unwrap().timestamp_us, start + 10_812);
    }

    #[test]
    fn the_lag_compares_the_heard_and_the_shown_timestamps() {
        let at = Instant::now();
        let heard = HeardAudio {
            timestamp_us: 1_000_000,
            at,
            recorded_at: at,
        };
        // 10 ms later the sample stamped 1_010_000 is heard.
        let shown = at + Duration::from_millis(10);
        assert_eq!(heard.timestamp_at(shown), 1_010_000);
        assert_eq!(heard.lag_us(1_050_000, shown), 40_000, "sound after");
        assert_eq!(heard.lag_us(1_000_000, shown), -10_000, "sound before");
        assert_eq!(heard.timestamp_at(at - Duration::from_millis(5)), 995_000);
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
