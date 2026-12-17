//! The host's video pipeline: captured frames in, encoded frames out.
//!
//! [`HostVideo`] ties the pieces of the host together on one thread:
//!
//! ```text
//! VideoSource --poll--> FramePacer --tick--> encoder --> VideoEvent::Frame
//!                                      ^
//!                     KeyframeScheduler (periodic IDR, requests)
//! ```
//!
//! * frames are polled from the [`VideoSource`] and paced at the target rate
//!   (repeats on a still screen, see [`crate::pacer`]);
//! * the encoder comes from an [`EncoderFactory`]: [`AutoEncoders`] in
//!   production (`open_encoder`, which keeps streams below 320x192 off
//!   VA-API and falls back to software), a fake in tests;
//! * when the frame size changes (the first frame, a resized window), a new
//!   encoder is opened and a [`VideoEvent::Config`] announces the new stream
//!   before its first frame, which is an IDR (every new encoder starts with
//!   one);
//! * the [`KeyframeScheduler`] decides when to force an IDR; its encoder
//!   backstop is the encoder's own keyframe period;
//! * [`HostVideo::set_profile`] changes the preset or frame rate during the
//!   session (only the host does, decision D6): the source is told the new
//!   output size, a rate change replaces the pacer on the same timeline
//!   (after its last tick, carrying the frame), and the encoder is rebuilt
//!   for the new profile. Frames captured before a preset change keep the
//!   old encoder until frames of the new size arrive, so the change opens
//!   one encoder, not two. On a still screen that can take until the next
//!   screen update: compositors send nothing until something changes;
//! * [`HostVideo::set_bitrate`] changes the target bitrate of the running
//!   encoder (the bitrate control, or the host by hand). It holds until the
//!   preset or frame rate changes, which starts again from the new preset's
//!   default. VA-API retunes in place; openh264 is rebuilt, which costs an
//!   IDR, so the caller should not change it often;
//! * per-buffer capture errors and single encode errors are counted and the
//!   stream goes on; an encoder that cannot be opened for a size drops the
//!   frames of that size until the size changes;
//! * when the encoder takes longer than the frame period on average
//!   ([`crate::encoder_load`], unless [`HostConfig::auto_lower`] is off), a
//!   [`VideoEvent::ProfileLowered`] says which profile comes next, and the
//!   caller applies it: [`HostVideo::take_lowering`], then
//!   [`HostVideo::set_profile`] with its source.
//!
//! It has no clock and no thread of its own: the caller passes the time of
//! each tick, which makes it testable with a [`ManualClock`](crate::ManualClock)
//! or plain instants. Encode times are read from the system clock (a test
//! can time them on another, [`HostVideo::time_encodes_with`]).

use std::sync::Arc;
use std::time::{Duration, Instant};

use v6cast_media::capture::{CaptureError, CapturedFrame, MediaEpoch};
use v6cast_media::codec::{bitrate_range, BackendPreference, H264Profile};
use v6cast_media::{
    open_encoder, Backend, CodecError, EncodeTiming, EncoderConfig, FrameRate, Preset, Resolution,
    VideoEncoder, VideoProfile,
};
use v6cast_protocol::{Codec, StreamConfig};

use crate::clock::{SharedClock, SystemClock};
use crate::config::HostConfig;
use crate::encoder_load::{self, EncoderLoad, Overload};
use crate::keyframe::{KeyframeScheduler, KeyframeStats};
use crate::pacer::{FramePacer, PacerStats};
use crate::source::{is_transient, output_for, VideoSource};

/// Opens encoders for the host pipeline.
pub trait EncoderFactory: Send {
    fn open(&mut self, config: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, CodecError>;
}

/// The production factory: [`open_encoder`] with a backend preference.
#[derive(Debug, Clone, Copy, Default)]
pub struct AutoEncoders(pub BackendPreference);

impl EncoderFactory for AutoEncoders {
    fn open(&mut self, config: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, CodecError> {
        Ok(Box::new(open_encoder(config, self.0)?))
    }
}

/// One encoded video frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVideo {
    /// Annex B access unit.
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// Microseconds since the media epoch: the tick time. Strictly
    /// increasing across the whole stream, rate changes included: order
    /// frames by it.
    pub timestamp_us: u64,
    /// Index of the tick on the current frame rate's cadence, counted from
    /// the epoch. Not an ordering or identity key: a rate change moves it to
    /// the new cadence's index for the same time, so it can go down (60 at
    /// 1 s on 60 fps is followed by 31 on 30 fps). For logs and for
    /// checking spacing within one cadence; use `timestamp_us` for order.
    pub tick: u64,
    /// The pacer repeated the previous captured frame.
    pub repeated: bool,
    pub backend: Backend,
}

/// What a tick produced.
#[derive(Debug)]
pub enum VideoEvent {
    /// A new stream starts with the next frame: announce it before sending
    /// that frame.
    Config(StreamConfig),
    Frame(EncodedVideo),
    /// One frame could not be encoded; the stream goes on.
    EncodeFailed(CodecError),
    /// No encoder opens for this size; its frames are dropped until the size
    /// changes.
    OpenFailed {
        size: Resolution,
        error: CodecError,
    },
    /// The encoder did not keep up with the frame rate: the profile goes
    /// down from `from` to `to` (see [`HostVideo::take_lowering`]).
    ProfileLowered {
        from: (Preset, FrameRate),
        to: (Preset, FrameRate),
        /// Average time the encoder took per frame.
        encode_time: Duration,
        /// The frame period it had to fit in.
        frame_period: Duration,
    },
}

/// Counters since the pipeline started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostVideoStats {
    pub frames: u64,
    pub keyframes: u64,
    pub encoders_opened: u64,
    pub encode_errors: u64,
    pub open_errors: u64,
    /// Capture errors for single buffers (empty, zero-size), skipped.
    pub skipped_buffers: u64,
    /// Bitrate changes applied to a running encoder.
    pub bitrate_changes: u64,
    pub bitrate_errors: u64,
    /// Profiles lowered because the encoder did not keep up.
    pub profiles_lowered: u64,
    /// Time in the encoder for frames the capture had just sent.
    pub new_frames: EncodeTimes,
    /// Time in the encoder for repeated frames (nothing new on screen).
    pub repeats: EncodeTimes,
}

/// Time the encode calls took, added up. `prepare`, `map` and `encode` come
/// from backends that measure them ([`v6cast_media::EncodeTiming`]); the rest
/// of `total` is the hand-over to the encoder's thread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncodeTimes {
    pub calls: u64,
    /// Whole calls, as the pipeline saw them.
    pub total: Duration,
    /// Calls whose backend reported where the time went.
    pub measured: u64,
    pub prepare: Duration,
    pub map: Duration,
    pub encode: Duration,
}

impl EncodeTimes {
    fn add(&mut self, took: Duration, timing: Option<EncodeTiming>) {
        self.calls += 1;
        self.total += took;
        if let Some(t) = timing {
            self.measured += 1;
            self.prepare += t.prepare;
            self.map += t.map;
            self.encode += t.encode;
        }
    }
}

/// What an encoder was opened for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Profile {
    size: Resolution,
    preset: Preset,
    rate: FrameRate,
}

struct OpenEncoder {
    encoder: Box<dyn VideoEncoder>,
    profile: Profile,
}

/// Most frames taken from a source in one poll, so a source that never runs
/// dry cannot hold the pipeline: twice the capture queue, which holds 4.
const MAX_POLLS: usize = 8;

/// The host's video pipeline. See the module docs.
pub struct HostVideo {
    epoch: MediaEpoch,
    preset: Preset,
    frame_rate: FrameRate,
    pacer: FramePacer<CapturedFrame>,
    /// When the last tick ran, on any pacer: a rate change starts after it.
    /// The current pacer alone does not know it when two changes come at
    /// one instant (the second finds a pacer that has not ticked yet).
    last_tick: Option<Instant>,
    /// Counters of the pacers replaced by rate changes.
    earlier_pacers: PacerStats,
    scheduler: KeyframeScheduler,
    factory: Box<dyn EncoderFactory>,
    encoder: Option<OpenEncoder>,
    /// Profile for which no encoder opened; not retried until it changes.
    failed: Option<Profile>,
    stream: Option<StreamConfig>,
    /// Bitrate asked for (bit/s); `None`: the preset's default.
    bitrate: Option<u32>,
    h264_profile: H264Profile,
    stats: HostVideoStats,
    /// Encode times; `None` when the profile is not lowered automatically.
    load: Option<EncoderLoad>,
    /// Times the encodes.
    stopwatch: SharedClock,
    /// Size of the last frame's capture, before scaling.
    source_size: Option<Resolution>,
    /// A lower profile decided at a tick, for the caller to apply.
    lower_to: Option<(Preset, FrameRate)>,
}

impl HostVideo {
    /// A pipeline for `config` on the `epoch` timeline. Ticks start at
    /// `now`, which may be well after the epoch (the portal dialog).
    pub fn new(
        config: &HostConfig,
        epoch: MediaEpoch,
        factory: Box<dyn EncoderFactory>,
        now: Instant,
    ) -> Self {
        Self {
            epoch,
            preset: config.preset,
            frame_rate: config.frame_rate,
            pacer: FramePacer::resume(epoch, config.frame_rate, now),
            last_tick: None,
            earlier_pacers: PacerStats::default(),
            scheduler: KeyframeScheduler::from_config(config),
            factory,
            encoder: None,
            failed: None,
            stream: None,
            bitrate: None,
            h264_profile: config.h264_profile,
            stats: HostVideoStats::default(),
            load: config
                .auto_lower
                .then(|| EncoderLoad::new(config.frame_rate)),
            stopwatch: Arc::new(SystemClock),
            source_size: None,
            lower_to: None,
        }
    }

    /// Times the encodes on `clock` instead of the system clock.
    pub fn time_encodes_with(&mut self, clock: SharedClock) {
        self.stopwatch = clock;
    }

    /// The lower profile decided when the encoder did not keep up, once:
    /// the caller applies it with [`HostVideo::set_profile`].
    pub fn take_lowering(&mut self) -> Option<(Preset, FrameRate)> {
        self.lower_to.take()
    }

    /// The bitrate the next encoder gets, and the running one should have.
    fn target_bitrate(&self) -> u32 {
        self.bitrate
            .unwrap_or_else(|| bitrate_range(self.preset, self.frame_rate).default_bps)
    }

    /// Sets the target bitrate in bit/s (`None`: the preset's default) for
    /// the running encoder and the next ones, until the preset or frame rate
    /// changes. Zero counts as `None`.
    pub fn set_bitrate(&mut self, bps: Option<u32>) {
        self.bitrate = bps.filter(|&b| b > 0);
        let target = self.target_bitrate();
        let Some(open) = self.encoder.as_mut() else {
            return;
        };
        if open.encoder.config().bitrate_bps == target {
            return;
        }
        match open.encoder.set_bitrate(target) {
            Ok(()) => self.stats.bitrate_changes += 1,
            Err(e) => {
                tracing::warn!("bitrate {target} not applied: {e}");
                self.stats.bitrate_errors += 1;
            }
        }
    }

    /// The running encoder's bitrate, else the target of the next one.
    pub fn bitrate(&self) -> u32 {
        self.encoder
            .as_ref()
            .map_or_else(|| self.target_bitrate(), |e| e.encoder.config().bitrate_bps)
    }

    /// Hands over a captured frame.
    pub fn push(&mut self, frame: CapturedFrame) {
        self.pacer.push(frame);
    }

    /// Takes every frame the source has ready (the newest wins at the next
    /// tick) and skips per-buffer errors. Returns an error that ends the
    /// capture.
    pub fn poll_source(&mut self, source: &mut dyn VideoSource) -> Result<(), CaptureError> {
        for _ in 0..MAX_POLLS {
            match source.poll() {
                Ok(Some(frame)) => self.push(frame),
                Ok(None) => break,
                Err(e) if is_transient(&e) => {
                    tracing::debug!("skipped a capture buffer: {e}");
                    self.stats.skipped_buffers += 1;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// A viewer or the fan-out wants a keyframe.
    pub fn request_keyframe(&mut self) {
        self.scheduler.request();
    }

    /// Changes the preset and frame rate at `now`. `source` is told the new
    /// output size; see the module docs for how the stream follows.
    pub fn set_profile(
        &mut self,
        preset: Preset,
        rate: FrameRate,
        source: &mut dyn VideoSource,
        now: Instant,
    ) {
        if (preset, rate) != (self.preset, self.frame_rate) {
            // A bitrate asked for the old profile does not fit the new one.
            self.bitrate = None;
            // The new profile's encoder is judged on its own.
            if let Some(load) = self.load.as_mut() {
                load.restart(rate);
            }
            self.lower_to = None;
        }
        if preset != self.preset {
            source.set_output(output_for(preset));
            self.preset = preset;
        }
        if rate != self.frame_rate {
            source.set_frame_rate(rate);
            // Start after the last tick of any pacer, so timestamps keep
            // increasing, and hand the new pacer the frame to send.
            let after = self.last_tick.map_or(now, |last| {
                now.max(last + std::time::Duration::from_nanos(1))
            });
            let new = FramePacer::resume(self.epoch, rate, after);
            let old = std::mem::replace(&mut self.pacer, new);
            let s = old.stats();
            let e = &mut self.earlier_pacers;
            e.ticks += s.ticks;
            e.repeated += s.repeated;
            e.dropped_frames += s.dropped_frames;
            e.skipped_ticks += s.skipped_ticks;
            e.idle_ticks += s.idle_ticks;
            if let Some(frame) = old.into_frame() {
                self.pacer.push(frame);
            }
            self.frame_rate = rate;
        }
    }

    /// When the next tick is due.
    pub fn next_tick_at(&self) -> Instant {
        self.pacer.next_tick_at()
    }

    /// Runs the tick due at `now`, if any.
    pub fn tick(&mut self, now: Instant) -> Vec<VideoEvent> {
        let mut events = Vec::new();
        let bitrate = self.target_bitrate();
        let Some(tick) = self.pacer.tick(now) else {
            return events;
        };
        self.last_tick = Some(tick.at);
        self.source_size = Some(tick.frame.source_size);
        let size = tick.frame.frame.resolution();
        let wanted = Profile {
            size,
            preset: self.preset,
            rate: self.frame_rate,
        };
        // A frame captured before a preset change: its size is not what the
        // current preset gives for its source.
        let stale = output_for(self.preset)
            .for_source(tick.frame.source_size)
            .is_ok_and(|expected| expected != size);
        let keep = self
            .encoder
            .as_ref()
            .is_some_and(|e| e.profile == wanted || (stale && e.profile.size == size));
        if !keep {
            if self.failed == Some(wanted) {
                return events;
            }
            let mut config =
                EncoderConfig::new(size, VideoProfile::new(self.preset, self.frame_rate));
            config.keyframe_interval = self.scheduler.encoder_backstop();
            config.bitrate_bps = bitrate;
            config.profile = self.h264_profile;
            match self.factory.open(&config) {
                Ok(encoder) => {
                    self.stats.encoders_opened += 1;
                    self.encoder = Some(OpenEncoder {
                        encoder,
                        profile: wanted,
                    });
                    self.failed = None;
                    let stream = StreamConfig {
                        preset: self.preset,
                        frame_rate: self.frame_rate,
                        width: u16::try_from(size.width).unwrap_or(u16::MAX),
                        height: u16::try_from(size.height).unwrap_or(u16::MAX),
                        codec: Codec::H264,
                    };
                    self.stream = Some(stream);
                    events.push(VideoEvent::Config(stream));
                }
                Err(error) => {
                    tracing::warn!("no encoder for {size}: {error}");
                    self.stats.open_errors += 1;
                    self.encoder = None;
                    self.stream = None;
                    self.failed = Some(wanted);
                    events.push(VideoEvent::OpenFailed { size, error });
                    return events;
                }
            }
        }
        let Some(open) = self.encoder.as_mut() else {
            return events;
        };
        if self.scheduler.should_request(tick.at) {
            open.encoder.request_keyframe();
        }
        let started = self.stopwatch.now();
        let encoded = open.encoder.encode(&tick.frame.frame, tick.timestamp_us);
        let took = self.stopwatch.now().saturating_duration_since(started);
        let timing = open.encoder.last_timing();
        if tick.repeated {
            self.stats.repeats.add(took, timing);
        } else {
            self.stats.new_frames.add(took, timing);
        }
        match encoded {
            Ok(Some(out)) => {
                self.scheduler.on_encoded(out.keyframe, tick.at);
                self.stats.frames += 1;
                self.stats.keyframes += u64::from(out.keyframe);
                events.push(VideoEvent::Frame(EncodedVideo {
                    data: out.data,
                    keyframe: out.keyframe,
                    timestamp_us: tick.timestamp_us,
                    tick: tick.index,
                    repeated: tick.repeated,
                    backend: open.encoder.backend(),
                }));
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!("encode failed: {error}");
                self.stats.encode_errors += 1;
                events.push(VideoEvent::EncodeFailed(error));
            }
        }
        if let Some(over) = self.load.as_mut().and_then(|l| l.record(tick.at, took)) {
            self.on_overload(over, size, &mut events);
        }
        events
    }

    /// The encoder of `size` frames did not keep up over a window.
    fn on_overload(&mut self, over: Overload, size: Resolution, events: &mut Vec<VideoEvent>) {
        let from = (self.preset, self.frame_rate);
        let source = self.source_size.unwrap_or(size);
        let Some(to) = encoder_load::lower(self.preset, self.frame_rate, source, size) else {
            tracing::debug!(
                "the encoder takes {:?} a frame of {:?}; nothing left to lower",
                over.average,
                over.period
            );
            return;
        };
        if self.lower_to.is_some() {
            return;
        }
        tracing::info!(
            "the encoder takes {:?} a frame of {:?}: lowering {from:?} to {to:?}",
            over.average,
            over.period
        );
        self.lower_to = Some(to);
        self.stats.profiles_lowered += 1;
        events.push(VideoEvent::ProfileLowered {
            from,
            to,
            encode_time: over.average,
            frame_period: over.period,
        });
    }

    /// The stream being sent, for a viewer that joins.
    pub fn stream_config(&self) -> Option<StreamConfig> {
        self.stream
    }

    pub fn stats(&self) -> HostVideoStats {
        self.stats
    }

    /// Pacer counters, including pacers replaced by rate changes.
    pub fn pacer_stats(&self) -> PacerStats {
        let (a, b) = (self.earlier_pacers, self.pacer.stats());
        PacerStats {
            ticks: a.ticks + b.ticks,
            repeated: a.repeated + b.repeated,
            dropped_frames: a.dropped_frames + b.dropped_frames,
            skipped_ticks: a.skipped_ticks + b.skipped_ticks,
            idle_ticks: a.idle_ticks + b.idle_ticks,
        }
    }

    /// The current preset and frame rate.
    pub fn profile(&self) -> (Preset, FrameRate) {
        (self.preset, self.frame_rate)
    }

    pub fn keyframe_stats(&self) -> KeyframeStats {
        self.scheduler.stats()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use v6cast_media::capture::OutputSize;
    use v6cast_media::codec::h264::{sps_payloads, sps_resolution};
    use v6cast_media::{EncodedFrame, YuvFrame};
    use v6cast_net::GroupToken;

    use super::*;

    #[test]
    fn encode_times_add_up_and_keep_the_parts_where_measured() {
        let ms = Duration::from_millis;
        let mut times = EncodeTimes::default();
        times.add(ms(30), None);
        times.add(
            ms(24),
            Some(EncodeTiming {
                prepare: ms(15),
                map: ms(12),
                encode: ms(8),
            }),
        );
        assert_eq!((times.calls, times.measured), (2, 1));
        assert_eq!(times.total, ms(54));
        assert_eq!(
            (times.prepare, times.map, times.encode),
            (ms(15), ms(12), ms(8))
        );
    }
    use crate::source::{output_for, Motion, Segment, SyntheticSource};
    use crate::{Clock, ManualClock, SharedClock};

    pub(crate) fn r(w: u32, h: u32) -> Resolution {
        Resolution::new(w, h)
    }

    pub(crate) fn host_config(preset: Preset, rate: FrameRate) -> HostConfig {
        let mut c = HostConfig::new(0, GroupToken::new([3u8; 16]).unwrap(), "host");
        c.preset = preset;
        c.frame_rate = rate;
        c
    }

    /// An encoder stand-in: an IDR when asked (and for its first frame),
    /// 1000 bytes for an IDR and 10 for a P frame; it fails the encodes
    /// whose numbers are listed.
    pub(crate) struct FakeEncoder {
        config: EncoderConfig,
        wants_idr: bool,
        count: u64,
        fail: Vec<u64>,
        retuned: Arc<Mutex<Vec<u32>>>,
        /// Time each encode spends on the clock.
        cost: Option<(ManualClock, Duration)>,
    }

    impl VideoEncoder for FakeEncoder {
        fn backend(&self) -> Backend {
            Backend::Software
        }
        fn config(&self) -> &EncoderConfig {
            &self.config
        }
        fn encode(
            &mut self,
            frame: &YuvFrame,
            timestamp_us: u64,
        ) -> Result<Option<EncodedFrame>, CodecError> {
            assert_eq!(frame.resolution(), self.config.resolution);
            if let Some((clock, cost)) = &self.cost {
                clock.advance(*cost);
            }
            self.count += 1;
            if self.fail.contains(&self.count) {
                return Err(CodecError::Backend {
                    backend: Backend::Software,
                    message: "fake failure".into(),
                });
            }
            let keyframe = std::mem::take(&mut self.wants_idr);
            Ok(Some(EncodedFrame {
                data: vec![0; if keyframe { 1000 } else { 10 }],
                keyframe,
                timestamp_us,
            }))
        }
        fn request_keyframe(&mut self) {
            self.wants_idr = true;
        }
        fn set_bitrate(&mut self, bps: u32) -> Result<(), CodecError> {
            if bps == 13 {
                return Err(CodecError::InvalidConfig("fake refuses 13 bit/s"));
            }
            self.config.bitrate_bps = bps;
            self.retuned.lock().unwrap().push(bps);
            Ok(())
        }
    }

    /// Opens fake encoders and records their configs and bitrate changes;
    /// sizes listed in `refuse` fail to open, and `fail` goes to every
    /// encoder. An encoder of a size listed in `costs` advances `clock` by
    /// that much at each encode.
    #[derive(Clone, Default)]
    pub(crate) struct FakeEncoders {
        pub opened: Arc<Mutex<Vec<EncoderConfig>>>,
        pub retuned: Arc<Mutex<Vec<u32>>>,
        pub refuse: Vec<Resolution>,
        pub fail: Vec<u64>,
        pub clock: Option<ManualClock>,
        pub costs: Vec<(Resolution, Duration)>,
    }

    impl EncoderFactory for FakeEncoders {
        fn open(&mut self, config: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, CodecError> {
            if self.refuse.contains(&config.resolution) {
                return Err(CodecError::Unavailable("fake encoder for this size"));
            }
            self.opened.lock().unwrap().push(config.clone());
            Ok(Box::new(FakeEncoder {
                config: config.clone(),
                wants_idr: true,
                count: 0,
                fail: self.fail.clone(),
                retuned: Arc::clone(&self.retuned),
                cost: self.clock.clone().zip(
                    self.costs
                        .iter()
                        .find(|(size, _)| *size == config.resolution)
                        .map(|&(_, cost)| cost),
                ),
            }))
        }
    }

    /// Wraps a factory and records the backend of each encoder it opens.
    pub(crate) struct Recording<F> {
        pub inner: F,
        pub backends: Arc<Mutex<Vec<(Resolution, Backend)>>>,
    }

    impl<F: EncoderFactory> EncoderFactory for Recording<F> {
        fn open(&mut self, config: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, CodecError> {
            let encoder = self.inner.open(config)?;
            self.backends
                .lock()
                .unwrap()
                .push((config.resolution, encoder.backend()));
            Ok(encoder)
        }
    }

    /// A host pipeline and a synthetic source on one manual clock.
    pub(crate) struct Rig {
        pub clock: ManualClock,
        pub video: HostVideo,
        pub source: SyntheticSource,
    }

    impl Rig {
        pub(crate) fn new(
            preset: Preset,
            rate: FrameRate,
            script: Vec<Segment>,
            factory: Box<dyn EncoderFactory>,
        ) -> Self {
            Self::with_config(
                &host_config(preset, rate),
                ManualClock::new(),
                script,
                factory,
            )
        }

        /// A rig for `config` on `clock`; encodes are timed on it too.
        pub(crate) fn with_config(
            config: &HostConfig,
            clock: ManualClock,
            script: Vec<Segment>,
            factory: Box<dyn EncoderFactory>,
        ) -> Self {
            let shared: SharedClock = Arc::new(clock.clone());
            let epoch = clock.epoch_now();
            let mut video = HostVideo::new(config, epoch, factory, clock.now());
            video.time_encodes_with(Arc::clone(&shared));
            let source = SyntheticSource::new(shared, epoch, script, output_for(config.preset));
            Self {
                clock,
                video,
                source,
            }
        }

        /// Runs every tick due within `for_` from now, polling the source
        /// before each, and returns all events.
        pub(crate) fn run(&mut self, for_: Duration) -> Vec<VideoEvent> {
            let end = self.clock.now() + for_;
            let mut events = Vec::new();
            loop {
                let at = self.video.next_tick_at();
                if at >= end {
                    break;
                }
                self.clock
                    .advance(at.saturating_duration_since(self.clock.now()));
                self.video.poll_source(&mut self.source).unwrap();
                events.extend(self.video.tick(self.clock.now()));
                if let Some((preset, rate)) = self.video.take_lowering() {
                    let now = self.clock.now();
                    self.video.set_profile(preset, rate, &mut self.source, now);
                }
            }
            self.clock
                .advance(end.saturating_duration_since(self.clock.now()));
            events
        }
    }

    pub(crate) fn frames(events: &[VideoEvent]) -> Vec<&EncodedVideo> {
        events
            .iter()
            .filter_map(|e| match e {
                VideoEvent::Frame(f) => Some(f),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn configs(events: &[VideoEvent]) -> Vec<StreamConfig> {
        events
            .iter()
            .filter_map(|e| match e {
                VideoEvent::Config(c) => Some(*c),
                _ => None,
            })
            .collect()
    }

    fn fake() -> (Box<dyn EncoderFactory>, FakeEncoders) {
        let f = FakeEncoders::default();
        (Box::new(f.clone()), f)
    }

    #[test]
    fn a_still_screen_is_encoded_at_a_constant_cadence() {
        let (factory, log) = fake();
        let script = vec![Segment::still(Duration::ZERO, r(1280, 720))];
        let mut rig = Rig::new(Preset::P720, FrameRate::Fps60, script, factory);
        let events = rig.run(Duration::from_secs(5));
        let out = frames(&events);
        assert_eq!(out.len(), 300, "5 s at 60 fps from one captured frame");
        for (n, f) in out.iter().enumerate() {
            assert_eq!(f.tick, n as u64);
            assert_eq!(f.timestamp_us, n as u64 * 1_000_000 / 60);
            assert_eq!(f.repeated, n > 0);
        }
        let idrs: Vec<u64> = out.iter().filter(|f| f.keyframe).map(|f| f.tick).collect();
        assert_eq!(idrs, vec![0, 120, 240], "an IDR every 2 s by the clock");
        assert_eq!(configs(&events).len(), 1);
        let opened = log.opened.lock().unwrap();
        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].resolution, r(1280, 720));
        assert_eq!(
            opened[0].keyframe_interval,
            Duration::from_secs(4),
            "the backstop"
        );
        assert_eq!(rig.video.stats().frames, 300);
    }

    #[test]
    fn encoders_open_at_the_preset_bitrate_with_the_configured_profile() {
        let (factory, log) = fake();
        let script = vec![Segment::moving(Duration::ZERO, r(1280, 720), 30)];
        let mut rig = Rig::new(Preset::P720, FrameRate::Fps60, script, factory);
        let default = bitrate_range(Preset::P720, FrameRate::Fps60).default_bps;
        assert_eq!(rig.video.bitrate(), default, "before any encoder");
        rig.run(Duration::from_millis(100));
        let opened = log.opened.lock().unwrap();
        assert_eq!(opened[0].bitrate_bps, default);
        assert_eq!(
            opened[0].profile,
            H264Profile::Main,
            "the HostConfig default"
        );
        assert_eq!(rig.video.bitrate(), default);
    }

    #[test]
    fn a_bitrate_change_retunes_the_running_encoder_and_the_next_ones() {
        let (factory, log) = fake();
        let script = vec![
            Segment::moving(Duration::from_secs(1), r(640, 368), 30),
            Segment::moving(Duration::from_secs(1), r(1280, 720), 30),
        ];
        let mut rig = Rig::new(Preset::Native, FrameRate::Fps30, script, factory);
        rig.run(Duration::from_millis(500));
        rig.video.set_bitrate(Some(12_000_000));
        assert_eq!(rig.video.bitrate(), 12_000_000);
        assert_eq!(*log.retuned.lock().unwrap(), vec![12_000_000]);
        // The same value again changes nothing.
        rig.video.set_bitrate(Some(12_000_000));
        assert_eq!(rig.video.stats().bitrate_changes, 1);
        // A new size opens a new encoder with the bitrate asked for.
        rig.run(Duration::from_secs(1));
        let opened = log.opened.lock().unwrap().clone();
        assert_eq!(opened.len(), 2);
        assert_eq!(opened[1].bitrate_bps, 12_000_000);
        // Back to the preset's default.
        rig.video.set_bitrate(None);
        let default = bitrate_range(Preset::Native, FrameRate::Fps30).default_bps;
        assert_eq!(rig.video.bitrate(), default);
        assert_eq!(log.retuned.lock().unwrap().last(), Some(&default));
    }

    #[test]
    fn a_profile_change_starts_from_the_new_presets_default_bitrate() {
        let (factory, log) = fake();
        let script = vec![Segment::moving(Duration::ZERO, r(1920, 1080), 30)];
        let mut rig = Rig::new(Preset::P1080, FrameRate::Fps60, script, factory);
        rig.run(Duration::from_millis(200));
        rig.video.set_bitrate(Some(20_000_000));
        let now = rig.clock.now();
        rig.video
            .set_profile(Preset::P720, FrameRate::Fps30, &mut rig.source, now);
        rig.run(Duration::from_secs(1));
        let opened = log.opened.lock().unwrap();
        let last = opened.last().unwrap();
        assert_eq!(last.resolution, r(1280, 720));
        assert_eq!(
            last.bitrate_bps,
            bitrate_range(Preset::P720, FrameRate::Fps30).default_bps
        );
    }

    #[test]
    fn a_refused_bitrate_is_counted_and_the_stream_goes_on() {
        let (factory, _) = fake();
        let script = vec![Segment::moving(Duration::ZERO, r(640, 368), 30)];
        let mut rig = Rig::new(Preset::Native, FrameRate::Fps30, script, factory);
        rig.run(Duration::from_millis(200));
        let before = rig.video.bitrate();
        rig.video.set_bitrate(Some(13));
        assert_eq!(rig.video.stats().bitrate_errors, 1);
        assert_eq!(rig.video.bitrate(), before, "the encoder kept its bitrate");
        assert!(!frames(&rig.run(Duration::from_millis(200))).is_empty());
        // Zero means the default.
        rig.video.set_bitrate(Some(0));
        assert_eq!(rig.video.bitrate(), before);
    }

    #[test]
    fn a_new_size_opens_a_new_encoder_announced_before_its_first_frame() {
        let (factory, log) = fake();
        let script = vec![
            Segment::moving(Duration::from_secs(1), r(640, 368), 30),
            Segment::moving(Duration::from_secs(1), r(1280, 720), 30),
        ];
        let mut rig = Rig::new(Preset::Native, FrameRate::Fps30, script, factory);
        let events = rig.run(Duration::from_secs(2));
        let sizes: Vec<(u16, u16)> = configs(&events)
            .iter()
            .map(|c| (c.width, c.height))
            .collect();
        assert_eq!(sizes, vec![(640, 368), (1280, 720)]);
        // Each Config is directly followed by an IDR frame.
        for (i, e) in events.iter().enumerate() {
            if let VideoEvent::Config(c) = e {
                assert_eq!(
                    (c.preset, c.frame_rate, c.codec),
                    (Preset::Native, FrameRate::Fps30, Codec::H264)
                );
                match &events[i + 1] {
                    VideoEvent::Frame(f) => {
                        assert!(f.keyframe, "the new stream starts with an IDR")
                    }
                    other => panic!("expected a frame after the config, got {other:?}"),
                }
            }
        }
        assert_eq!(log.opened.lock().unwrap().len(), 2);
        assert_eq!(rig.video.stream_config().map(|c| c.width), Some(1280));
    }

    #[test]
    fn empty_buffers_are_skipped_and_the_last_frame_repeats() {
        let (factory, _) = fake();
        let script = vec![
            Segment::still(Duration::from_millis(500), r(640, 368)),
            Segment {
                duration: Duration::from_secs(1),
                source: r(640, 368),
                motion: Motion::EmptyBuffers { fps: 10 },
            },
            Segment::still(Duration::ZERO, r(640, 368)),
        ];
        let mut rig = Rig::new(Preset::Native, FrameRate::Fps30, script, factory);
        let events = rig.run(Duration::from_secs(2));
        assert_eq!(
            frames(&events).len(),
            60,
            "every tick still produces a frame"
        );
        assert_eq!(
            rig.video.stats().skipped_buffers,
            10,
            "one per empty buffer"
        );
        assert_eq!(configs(&events).len(), 1, "no new stream for bad buffers");
    }

    #[test]
    fn an_error_that_ends_the_capture_is_returned() {
        struct Gone;
        impl VideoSource for Gone {
            fn poll(&mut self) -> Result<Option<CapturedFrame>, CaptureError> {
                Err(CaptureError::Closed)
            }
            fn set_output(&mut self, _output: OutputSize) {}
        }
        let (factory, _) = fake();
        let clock = ManualClock::new();
        let config = host_config(Preset::P720, FrameRate::Fps30);
        let mut video = HostVideo::new(&config, clock.epoch_now(), factory, clock.now());
        assert!(matches!(
            video.poll_source(&mut Gone),
            Err(CaptureError::Closed)
        ));
        // A source that never runs dry cannot hold the pipeline.
        struct Endless;
        impl VideoSource for Endless {
            fn poll(&mut self) -> Result<Option<CapturedFrame>, CaptureError> {
                Err(CaptureError::BadFrame("empty buffer"))
            }
            fn set_output(&mut self, _output: OutputSize) {}
        }
        assert!(video.poll_source(&mut Endless).is_ok());
        // The literal, not MAX_POLLS: a change of the limit shows up here.
        assert_eq!(video.stats().skipped_buffers, 8);
    }

    #[test]
    fn a_size_without_an_encoder_is_dropped_until_the_size_changes() {
        let log = FakeEncoders {
            refuse: vec![r(200, 100)],
            ..Default::default()
        };
        let script = vec![
            Segment::moving(Duration::from_millis(500), r(200, 100), 30),
            Segment::moving(Duration::from_millis(500), r(640, 368), 30),
        ];
        let mut rig = Rig::new(
            Preset::Native,
            FrameRate::Fps30,
            script,
            Box::new(log.clone()),
        );
        let events = rig.run(Duration::from_secs(1));
        let failed = events
            .iter()
            .filter(|e| matches!(e, VideoEvent::OpenFailed { size, .. } if *size == r(200, 100)))
            .count();
        assert_eq!(failed, 1, "tried once, not at every tick");
        let out = frames(&events);
        assert_eq!(out.len(), 15, "only the 640x368 half is sent");
        assert!(out[0].keyframe);
        assert_eq!(rig.video.stats().open_errors, 1);
    }

    #[test]
    fn a_failed_encode_is_reported_and_the_stream_goes_on() {
        let log = FakeEncoders {
            fail: vec![5],
            ..Default::default()
        };
        let script = vec![Segment::still(Duration::ZERO, r(640, 368))];
        let mut rig = Rig::new(Preset::Native, FrameRate::Fps30, script, Box::new(log));
        let events = rig.run(Duration::from_secs(1));
        assert_eq!(frames(&events).len(), 29);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, VideoEvent::EncodeFailed(_)))
                .count(),
            1
        );
        assert_eq!(rig.video.stats().encode_errors, 1);
    }

    #[test]
    fn a_keyframe_request_is_served_after_the_spacing() {
        let (factory, _) = fake();
        let script = vec![Segment::still(Duration::ZERO, r(640, 368))];
        let mut rig = Rig::new(Preset::Native, FrameRate::Fps30, script, factory);
        rig.run(Duration::from_millis(100));
        rig.video.request_keyframe();
        let events = rig.run(Duration::from_secs(1));
        let idrs: Vec<u64> = frames(&events)
            .iter()
            .filter(|f| f.keyframe)
            .map(|f| f.tick)
            .collect();
        assert_eq!(idrs, vec![15], "500 ms after the first IDR");
    }

    impl Rig {
        pub(crate) fn set_profile(&mut self, preset: Preset, rate: FrameRate) {
            let now = self.clock.now();
            self.video.set_profile(preset, rate, &mut self.source, now);
        }
    }

    fn assert_increasing(events: &[VideoEvent]) {
        let ts: Vec<u64> = frames(events).iter().map(|f| f.timestamp_us).collect();
        assert!(
            ts.windows(2).all(|w| w[1] > w[0]),
            "timestamps go back: {ts:?}"
        );
    }

    #[test]
    fn a_preset_and_rate_change_opens_one_new_encoder() {
        let (factory, log) = fake();
        let script = vec![Segment::moving(Duration::ZERO, r(1920, 1080), 30)];
        let mut rig = Rig::new(Preset::P1080, FrameRate::Fps60, script, factory);
        let mut events = rig.run(Duration::from_secs(1));
        let before = events.len();
        rig.set_profile(Preset::P720, FrameRate::Fps30);
        events.extend(rig.run(Duration::from_secs(1)));
        let streams: Vec<_> = configs(&events)
            .iter()
            .map(|c| (c.width, c.height, c.preset, c.frame_rate))
            .collect();
        assert_eq!(
            streams,
            vec![
                (1920, 1080, Preset::P1080, FrameRate::Fps60),
                (1280, 720, Preset::P720, FrameRate::Fps30),
            ],
            "no encoder for the frames still in flight"
        );
        let opened: Vec<_> = log
            .opened
            .lock()
            .unwrap()
            .iter()
            .map(|c| (c.resolution, c.frame_rate))
            .collect();
        assert_eq!(
            opened,
            vec![
                (r(1920, 1080), FrameRate::Fps60),
                (r(1280, 720), FrameRate::Fps30)
            ]
        );
        assert_increasing(&events);
        // After the change: ticks 33.3 ms apart, and the new stream starts
        // with an IDR right after its Config.
        let after: Vec<&EncodedVideo> = frames(&events[before..]);
        assert!(after
            .windows(2)
            .all(|w| (33_333..=33_334).contains(&(w[1].timestamp_us - w[0].timestamp_us))));
        let config_at = events
            .iter()
            .rposition(|e| matches!(e, VideoEvent::Config(_)))
            .unwrap();
        assert!(matches!(&events[config_at + 1], VideoEvent::Frame(f) if f.keyframe));
        assert_eq!(rig.video.profile(), (Preset::P720, FrameRate::Fps30));
    }

    /// A rig whose encoders take `costs` of the clock per frame.
    fn slow_rig(auto_lower: bool, costs: Vec<(Resolution, Duration)>) -> (Rig, FakeEncoders) {
        let clock = ManualClock::new();
        let log = FakeEncoders {
            clock: Some(clock.clone()),
            costs,
            ..FakeEncoders::default()
        };
        let mut config = host_config(Preset::P1080, FrameRate::Fps60);
        config.auto_lower = auto_lower;
        let script = vec![Segment::moving(Duration::ZERO, r(1920, 1080), 60)];
        let rig = Rig::with_config(&config, clock, script, Box::new(log.clone()));
        (rig, log)
    }

    fn lowered(events: &[VideoEvent]) -> Vec<((Preset, FrameRate), (Preset, FrameRate))> {
        events
            .iter()
            .filter_map(|e| match e {
                VideoEvent::ProfileLowered { from, to, .. } => Some((*from, *to)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_slow_encoder_lowers_the_rate_and_keeps_the_size() {
        // 20 ms a frame at 1080p: over 16.7 ms, well within 33.3 ms.
        let (mut rig, log) = slow_rig(true, vec![(r(1920, 1080), Duration::from_millis(20))]);
        let events = rig.run(Duration::from_secs(20));
        assert_eq!(
            lowered(&events),
            vec![(
                (Preset::P1080, FrameRate::Fps60),
                (Preset::P1080, FrameRate::Fps30)
            )]
        );
        let event = events
            .iter()
            .find(|e| matches!(e, VideoEvent::ProfileLowered { .. }))
            .unwrap();
        assert!(matches!(
            event,
            VideoEvent::ProfileLowered { encode_time, frame_period, .. }
                if *encode_time == Duration::from_millis(20)
                    && *frame_period == encoder_load::period_of(FrameRate::Fps60)
        ));
        let opened: Vec<_> = log
            .opened
            .lock()
            .unwrap()
            .iter()
            .map(|c| (c.resolution, c.frame_rate))
            .collect();
        assert_eq!(
            opened,
            vec![
                (r(1920, 1080), FrameRate::Fps60),
                (r(1920, 1080), FrameRate::Fps30)
            ]
        );
        assert_eq!(rig.video.profile(), (Preset::P1080, FrameRate::Fps30));
        assert_eq!(rig.video.stats().profiles_lowered, 1);
        assert_increasing(&events);
    }

    #[test]
    fn an_encoder_too_slow_for_1080p_30_goes_to_720p_then_stays() {
        // 40 ms a frame at 1080p: too slow even for 30 fps; 720p is fine.
        let (mut rig, _) = slow_rig(
            true,
            vec![
                (r(1920, 1080), Duration::from_millis(40)),
                (r(1280, 720), Duration::from_millis(18)),
            ],
        );
        let events = rig.run(Duration::from_secs(30));
        assert_eq!(
            lowered(&events),
            vec![
                (
                    (Preset::P1080, FrameRate::Fps60),
                    (Preset::P1080, FrameRate::Fps30)
                ),
                (
                    (Preset::P1080, FrameRate::Fps30),
                    (Preset::P720, FrameRate::Fps30)
                ),
            ]
        );
        assert_eq!(rig.video.profile(), (Preset::P720, FrameRate::Fps30));
    }

    #[test]
    fn nothing_is_lowered_below_720p_30() {
        // 50 ms a frame: too slow even for 30 fps.
        let (mut rig, _) = slow_rig(
            true,
            vec![
                (r(1920, 1080), Duration::from_millis(50)),
                (r(1280, 720), Duration::from_millis(50)),
            ],
        );
        let events = rig.run(Duration::from_secs(40));
        assert_eq!(lowered(&events).len(), 2);
        assert_eq!(rig.video.profile(), (Preset::P720, FrameRate::Fps30));
        assert_eq!(rig.video.stats().profiles_lowered, 2);
    }

    #[test]
    fn a_fixed_profile_is_never_lowered() {
        let (mut rig, _) = slow_rig(false, vec![(r(1920, 1080), Duration::from_millis(25))]);
        let events = rig.run(Duration::from_secs(20));
        assert!(lowered(&events).is_empty());
        assert_eq!(rig.video.profile(), (Preset::P1080, FrameRate::Fps60));
    }

    #[test]
    fn a_rate_change_on_a_still_screen_keeps_sending_the_frame() {
        let (factory, log) = fake();
        let script = vec![Segment::still(Duration::ZERO, r(1280, 720))];
        let mut rig = Rig::new(Preset::P720, FrameRate::Fps60, script, factory);
        let mut events = rig.run(Duration::from_millis(500));
        rig.set_profile(Preset::P720, FrameRate::Fps30);
        events.extend(rig.run(Duration::from_millis(500)));
        assert_eq!(
            frames(&events).len(),
            30 + 15,
            "the carried frame keeps going"
        );
        assert_increasing(&events);
        let rates: Vec<_> = configs(&events).iter().map(|c| c.frame_rate).collect();
        assert_eq!(rates, vec![FrameRate::Fps60, FrameRate::Fps30]);
        assert_eq!(log.opened.lock().unwrap().len(), 2);
        let s = rig.video.pacer_stats();
        assert_eq!(
            (s.ticks, s.skipped_ticks, s.idle_ticks),
            (45, 0, 0),
            "{s:?}"
        );
    }

    #[test]
    fn a_preset_change_at_the_same_size_rebuilds_at_once() {
        let (factory, _) = fake();
        let script = vec![Segment::still(Duration::ZERO, r(2560, 1440))];
        let mut rig = Rig::new(Preset::Native, FrameRate::Fps30, script, factory);
        rig.run(Duration::from_millis(100));
        rig.set_profile(Preset::P1440, FrameRate::Fps30);
        let events = rig.run(Duration::from_millis(100));
        let c = configs(&events);
        assert_eq!(c.len(), 1, "2560x1440 at 1440p is the same size: no wait");
        assert_eq!((c[0].preset, c[0].width), (Preset::P1440, 2560));
    }

    #[test]
    fn a_preset_change_on_a_still_screen_waits_for_the_next_update() {
        // Compositors send nothing while the screen is still, so the old
        // stream goes on until the next update brings a frame of the new size.
        let (factory, _) = fake();
        let script = vec![
            Segment::still(Duration::from_secs(1), r(1920, 1080)),
            Segment::still(Duration::ZERO, r(1920, 1080)),
        ];
        let mut rig = Rig::new(Preset::P1080, FrameRate::Fps30, script, factory);
        rig.run(Duration::from_millis(500));
        rig.set_profile(Preset::P720, FrameRate::Fps30);
        let waiting = rig.run(Duration::from_millis(400));
        assert!(configs(&waiting).is_empty());
        assert!(frames(&waiting).iter().all(|f| f.repeated));
        let updated = rig.run(Duration::from_millis(200));
        let c = configs(&updated);
        assert_eq!((c.len(), c[0].width, c[0].height), (1, 1280, 720));
    }

    #[test]
    fn switching_from_1080p60_to_720p30_starts_a_720p_stream() {
        // Real encoders: openh264 in CI; with a VA-API device both sizes are
        // above its 320x192 minimum and run on VA-API.
        let backends = Arc::new(Mutex::new(Vec::new()));
        let factory = Box::new(Recording {
            inner: AutoEncoders(BackendPreference::Auto),
            backends: Arc::clone(&backends),
        });
        let script = vec![Segment::moving(Duration::ZERO, r(1920, 1080), 30)];
        let mut rig = Rig::new(Preset::P1080, FrameRate::Fps60, script, factory);
        let mut events = rig.run(Duration::from_millis(300));
        rig.set_profile(Preset::P720, FrameRate::Fps30);
        events.extend(rig.run(Duration::from_millis(300)));
        assert_increasing(&events);
        let config_at = events
            .iter()
            .rposition(|e| matches!(e, VideoEvent::Config(_)))
            .unwrap();
        let VideoEvent::Config(c) = &events[config_at] else {
            unreachable!()
        };
        assert_eq!(
            (c.width, c.height, c.frame_rate),
            (1280, 720, FrameRate::Fps30)
        );
        let VideoEvent::Frame(first) = &events[config_at + 1] else {
            panic!("a frame follows the config")
        };
        assert!(first.keyframe, "the 720p stream starts with an IDR");
        let sps = sps_payloads(&first.data);
        assert_eq!(sps_resolution(sps[0]), Some(r(1280, 720)), "a new SPS");
        let opened = backends.lock().unwrap().clone();
        assert_eq!(opened.len(), 2, "{opened:?}");
        let vaapi = v6cast_media::codec::probe()
            .iter()
            .any(|c| c.backend == Backend::Vaapi && c.encode);
        if vaapi {
            assert!(
                opened.iter().all(|(_, b)| *b == Backend::Vaapi),
                "{opened:?}"
            );
        }
    }

    #[test]
    fn repeated_frames_of_a_still_screen_are_small() {
        let script = vec![Segment::still(Duration::ZERO, r(640, 368))];
        let factory = Box::new(AutoEncoders(BackendPreference::SoftwareOnly));
        let mut rig = Rig::new(Preset::Native, FrameRate::Fps30, script, factory);
        let events = rig.run(Duration::from_secs(1));
        let out = frames(&events);
        assert_eq!(out.len(), 30);
        let idr = out[0].data.len();
        assert!(out[0].keyframe && idr > 2000, "IDR of {idr} bytes");
        for f in &out[1..] {
            assert!(f.repeated && !f.keyframe);
            assert!(
                f.data.len() < 200,
                "repeat at tick {} is {} bytes",
                f.tick,
                f.data.len()
            );
        }
    }

    #[test]
    fn a_window_shrunk_below_320x192_is_encoded_in_software() {
        // Real encoders. With a VA-API device (the container with /dev/dri)
        // the 640x368 part may run on VA-API; 200x100 never does.
        let backends = Arc::new(Mutex::new(Vec::new()));
        let factory = Box::new(Recording {
            inner: AutoEncoders(BackendPreference::Auto),
            backends: Arc::clone(&backends),
        });
        let script = vec![
            Segment::moving(Duration::from_millis(500), r(640, 368), 30),
            Segment::moving(Duration::from_millis(500), r(200, 100), 30),
        ];
        let mut rig = Rig::new(Preset::Native, FrameRate::Fps30, script, factory);
        let events = rig.run(Duration::from_secs(1));
        let opened = backends.lock().unwrap().clone();
        assert_eq!(opened.len(), 2, "{opened:?}");
        assert_eq!(opened[1], (r(200, 100), Backend::Software));
        let vaapi = v6cast_media::codec::probe()
            .iter()
            .any(|c| c.backend == Backend::Vaapi && c.encode);
        if vaapi {
            assert_eq!(opened[0], (r(640, 368), Backend::Vaapi));
        }
        // The first 200x100 frame is an IDR whose SPS says 200x100.
        let small = frames(&events)
            .into_iter()
            .find(|f| f.backend == Backend::Software && f.keyframe && f.tick >= 15)
            .expect("an IDR for the small window");
        assert_eq!(
            sps_resolution(sps_payloads(&small.data)[0]),
            Some(r(200, 100))
        );
    }
}
