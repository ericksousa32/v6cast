//! v6cast-runtime: connects the network engine to the media pipeline.
//!
//! A **host** captures a monitor or window, encodes it once and sends the same
//! stream to every viewer; a **viewer** receives, decodes and shows it.
//! Windows is a viewer only in this stage (no Windows capture yet).
//!
//! ```text
//! host:   capture -> pacer -> encoder -> fragmenter -> FanOut -> QUIC datagrams
//!                     ^          ^                        |
//!                     |    keyframe scheduler <-----------+  (keyframe wanted,
//!                     |          ^                            viewer requests)
//! viewer: QUIC datagrams -> telemetry -> reassembler -> gate -> decoder -> renderer
//!         control stream: StreamConfig (host -> viewer),
//!                         KeyframeRequest, TelemetryReport (viewer -> host)
//! ```
//!
//! Threads: networking runs on tokio, as in `v6cast-net`. Capture, encode,
//! decode and audio run on their own threads with bounded channels, as in
//! `v6cast-media`; nothing blocking runs on the async executor, and every
//! thread is owned and joined on shutdown.
//!
//! Every decision that depends on time reads a [`Clock`], so the logic is
//! tested with a [`ManualClock`] and without a GPU or a real network.
//!
//! Built so far: [`config`] (host and viewer settings), [`error`],
//! [`clock`], the host:
//!
//! * the video side up to the encoder: a [`source`] (portal capture or a
//!   synthetic script), the [`pacer`], the [`keyframe`] scheduler, the
//!   [`host_video`] pipeline that ties them to an encoder with size, preset
//!   and frame-rate changes, and the [`host_thread`] that runs it on the
//!   clock (`examples/host_pipeline.rs` runs it on a real capture);
//! * the network side: the [`host_session`] accepts viewers, sends each the
//!   `StreamConfig` before its first IDR, fans the stream out through the
//!   [`broadcast`]er, answers keyframe requests (dropping those an IDR
//!   already answers, see [`keyframe_cover`]), keeps telemetry and reports
//!   preset requests without applying them (D6). It is built for up to 4
//!   viewers at once and tested with up to 6, no more;
//!
//! and the viewer:
//!
//! * the [`viewer_session`] connects to a host, reassembles its datagrams,
//!   keeps and reports its `StreamConfig`, sends telemetry and forwards
//!   preset requests (the host decides, D6);
//! * the [`frame_gate`] passes only frames the decoder can use and asks the
//!   host for an IDR after a gap, a full decode queue or a decode failure;
//! * the [`viewer_video`] thread decodes and keeps the newest [`Picture`]
//!   for the renderer, which draws it (S5 adds a window).
//!
//! The host's bitrate follows the viewers' paths ([`bitrate_control`]):
//! down at once on loss or a growing queue, up slowly on clean paths, the
//! frame rate untouched.
//!
//! The host's audio ([`host_audio`]): the capture is encoded with Opus on its
//! own thread and sent next to the video, on the same clock; the viewer is
//! told about it with an `AudioConfig` when it joins. The viewer plays it
//! ([`viewer_audio`]): a jitter buffer of 40 ms, Opus loss concealment, and a
//! slow rate correction against the drift between the two sound cards.

#![forbid(unsafe_code)]

pub mod bitrate_control;
pub mod broadcast;
pub mod clock;
pub mod config;
pub mod encoder_load;
pub mod error;
pub mod frame_gate;
pub mod host_audio;
pub mod host_session;
pub mod host_thread;
pub mod host_video;
pub mod keyframe;
pub mod keyframe_cover;
pub mod pacer;
pub mod source;
pub mod viewer_audio;
pub mod viewer_session;
pub mod viewer_video;

pub use bitrate_control::{BitrateChange, BitrateController, BitrateReason, PathSignal};
pub use broadcast::{
    AudioBroadcastStats, AudioBroadcaster, BroadcastStats, SentFrame, VideoBroadcaster,
};
pub use clock::{Clock, ManualClock, SharedClock, SystemClock};
pub use config::{HostConfig, ViewerConfig};
pub use encoder_load::{EncoderLoad, Overload};
pub use error::{ConfigError, Result, RuntimeError};
pub use frame_gate::{FrameGate, GateStats, Verdict};
pub use host_audio::{
    off_reason, AudioInput, AudioSetup, AudioThreadError, HostAudio, HostAudioStats, ScriptedAudio,
};
pub use host_session::{
    HostEvent, HostSession, LeaveReason, SessionError, SessionReport, SessionSettings,
    SessionStats, SinkWrapper, ViewerId, ViewerInfo,
};
pub use host_thread::{HostVideoThread, ThreadError, VideoCommand, VideoSnapshot};
pub use host_video::{
    AutoEncoders, EncodeTimes, EncodedVideo, EncoderFactory, HostVideo, HostVideoStats, VideoEvent,
};
pub use keyframe::{KeyframeScheduler, KeyframeStats};
pub use keyframe_cover::KeyframeCover;
pub use pacer::{FramePacer, PacedFrame, PacerStats, Tick};
pub use source::{Motion, Segment, SyntheticSource, VideoSource};
pub use viewer_audio::{
    AudioOutput, AudioPlayStats, DeviceOutput, HeardAudio, ManualOutput, OutputGuard, Volume,
    DEFAULT_AUDIO_DELAY,
};
pub use viewer_session::{
    EndReason, ViewerEvent, ViewerReport, ViewerSession, ViewerSettings, ViewerStats,
};
pub use viewer_video::{
    DecodeStats, DecodeThreadError, Picture, Pictures, ReceivedFrame, ShapeCount, ViewerVideoThread,
};
