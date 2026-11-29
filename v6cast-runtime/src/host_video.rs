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
//! * per-buffer capture errors and single encode errors are counted and the
//!   stream goes on; an encoder that cannot be opened for a size drops the
//!   frames of that size until the size changes.
//!
//! It has no clock and no thread of its own: the caller passes the time of
//! each tick, which makes it testable with a [`ManualClock`](crate::ManualClock)
//! or plain instants.

use std::time::Instant;

use v6cast_media::capture::{CaptureError, CapturedFrame, MediaEpoch};
use v6cast_media::codec::BackendPreference;
use v6cast_media::{
    open_encoder, Backend, CodecError, EncoderConfig, FrameRate, Preset, Resolution, VideoEncoder,
    VideoProfile,
};
use v6cast_protocol::{Codec, StreamConfig};

use crate::config::HostConfig;
use crate::keyframe::{KeyframeScheduler, KeyframeStats};
use crate::pacer::{FramePacer, PacerStats};
use crate::source::{is_transient, VideoSource};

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
    /// Microseconds since the media epoch: the tick time.
    pub timestamp_us: u64,
    /// Tick number since the epoch.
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
}

struct OpenEncoder {
    encoder: Box<dyn VideoEncoder>,
    size: Resolution,
}

/// Most frames taken from a source in one poll, so a source that never runs
/// dry cannot hold the pipeline.
const MAX_POLLS: usize = 64;

/// The host's video pipeline. See the module docs.
pub struct HostVideo {
    preset: Preset,
    frame_rate: FrameRate,
    pacer: FramePacer<CapturedFrame>,
    scheduler: KeyframeScheduler,
    factory: Box<dyn EncoderFactory>,
    encoder: Option<OpenEncoder>,
    /// Size for which no encoder opened; not retried until the size changes.
    failed_size: Option<Resolution>,
    stream: Option<StreamConfig>,
    stats: HostVideoStats,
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
            preset: config.preset,
            frame_rate: config.frame_rate,
            pacer: FramePacer::resume(epoch, config.frame_rate, now),
            scheduler: KeyframeScheduler::from_config(config),
            factory,
            encoder: None,
            failed_size: None,
            stream: None,
            stats: HostVideoStats::default(),
        }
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

    /// When the next tick is due.
    pub fn next_tick_at(&self) -> Instant {
        self.pacer.next_tick_at()
    }

    /// Runs the tick due at `now`, if any.
    pub fn tick(&mut self, now: Instant) -> Vec<VideoEvent> {
        let mut events = Vec::new();
        let Some(tick) = self.pacer.tick(now) else {
            return events;
        };
        let size = tick.frame.frame.resolution();
        if self.encoder.as_ref().map(|e| e.size) != Some(size) {
            if self.failed_size == Some(size) {
                return events;
            }
            let mut config =
                EncoderConfig::new(size, VideoProfile::new(self.preset, self.frame_rate));
            config.keyframe_interval = self.scheduler.encoder_backstop();
            match self.factory.open(&config) {
                Ok(encoder) => {
                    self.stats.encoders_opened += 1;
                    self.encoder = Some(OpenEncoder { encoder, size });
                    self.failed_size = None;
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
                    self.failed_size = Some(size);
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
        match open.encoder.encode(&tick.frame.frame, tick.timestamp_us) {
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
        events
    }

    /// The stream being sent, for a viewer that joins.
    pub fn stream_config(&self) -> Option<StreamConfig> {
        self.stream
    }

    pub fn stats(&self) -> HostVideoStats {
        self.stats
    }

    pub fn pacer_stats(&self) -> PacerStats {
        self.pacer.stats()
    }

    pub fn keyframe_stats(&self) -> KeyframeStats {
        self.scheduler.stats()
    }
}
