//! The host's network session: viewers come and go, every one gets the same
//! encoded stream.
//!
//! ```text
//! HostVideoThread --VideoEvent--> bridge thread --> pump task --> FanOut --> viewers
//!                                                      |
//!            accept task --> one task per viewer <-----+-- StreamConfig (control stream)
//! ```
//!
//! [`HostSession::start`] binds a [`Server`] on its own tokio runtime and runs
//! the [`HostVideoThread`]; it is a plain blocking API, for a thread that is
//! not inside an async context.
//!
//! * **Joining.** A viewer that passed the token check is first sent the
//!   current [`StreamConfig`] on its control stream, then added to the
//!   [`FanOut`], which holds its video until the next IDR; the host asks the
//!   encoder for one at once. The IDR comes within one tick when the
//!   keyframe spacing (D8, 500 ms) has passed since the last one, otherwise
//!   when it passes: a new viewer has its IDR within 500 ms plus one tick
//!   of joining (the S3 acceptance). The spacing is not cut short for a
//!   join: it is what keeps two IDRs from coming in a row, which VA-API
//!   encoders do not take. A wrong token never gets this far: `v6cast-net`
//!   closes the connection during the handshake.
//! * **Stream changes.** When the pipeline starts a new stream (a new
//!   capture size, or a preset or rate change by [`HostSession::set_profile`]),
//!   every viewer is sent the new `StreamConfig` before the
//!   stream's first frame, an IDR, is broadcast. Control messages and
//!   datagrams travel separately, so "before" means queued first; a viewer
//!   still has to cope with an IDR that overtakes its `StreamConfig`, and
//!   with the last frames of the old stream read after it.
//! * **Control messages from viewers.** A `KeyframeRequest` that an IDR
//!   already sent answers is dropped ([`crate::keyframe_cover`]); any other
//!   asks the encoder for an IDR, within the keyframe spacing. A
//!   `TelemetryReport` is kept per viewer ([`ViewerInfo::telemetry`]) and
//!   feeds the bitrate control (below). A `PresetRequest` is reported as
//!   [`HostEvent::PresetRequested`] and not applied: only the host changes
//!   the stream (D6). A viewer gets at most one such event per
//!   [`PRESET_EVENT_INTERVAL`]: requests in between only update
//!   [`ViewerInfo::preset_request`], and the latest of them is reported
//!   when the interval ends, so a flood from one viewer cannot fill the
//!   event queue. Anything else is ignored and counted.
//! * **Slow viewers** do not hold the host. Datagrams never wait: the fan-out
//!   skips a frame for a viewer without room. A `StreamConfig` that cannot be
//!   queued within [`SessionSettings::config_timeout`] disconnects that
//!   viewer. That only happens once its control stream's flow-control
//!   window is full: a viewer that stopped reading is found out at the
//!   first stream change that no longer fits, not before (a config is a few
//!   bytes, the window holds many).
//!
//!   A viewer whose datagram buffer stays full skips frames, and its
//!   report then shows the loss: the bitrate control lowers the stream
//!   for everyone until that viewer keeps up (one stream, the worst path
//!   sets it). Until then it waits for an IDR again and again, so the host
//!   sends one per keyframe spacing (500 ms).
//! * **Audio.** [`HostSession::start_with_audio`] also sends the host's audio
//!   ([`crate::host_audio`]): each viewer is sent the [`AudioConfig`] when it
//!   joins, before its `StreamConfig`, then the Opus packets as audio
//!   datagrams, which the fan-out never holds back for an IDR. A session
//!   without audio (or whose capture is silent) sends an `AudioConfig` that
//!   says why. The audio's bitrate is kept out of the video's budget: the
//!   adaptive control's ceiling is the preset's maximum less the audio.
//! * **Bitrate.** Unless [`SessionSettings::adaptive_bitrate`] is off or the
//!   host fixed one ([`HostSession::set_bitrate`]), a task updates a
//!   [`BitrateController`] once a second with each
//!   joined viewer's fresh loss report (bounded there) and QUIC round trip,
//!   and reports each change as [`HostEvent::BitrateChanged`]. See
//!   [`crate::bitrate_control`].
//! * **Leaving.** A viewer that closes, times out or breaks the protocol is
//!   removed; the others are not affected.
//! * **Stopping.** [`HostSession::stop`] stops the video thread, closes every
//!   connection and the server, waits (up to 500 ms) until the viewers have
//!   been sent their close frames, and shuts the runtime down, within a time
//!   limit. Dropping the session does the same.
//! * **Scale.** Built for sharing a screen with a few people, one unicast
//!   copy of the stream per viewer: up to 4 viewers at once, tested with up
//!   to 6 for headroom. Nothing is promised, tuned or tested above that.
//!
//! What happens is reported as [`HostEvent`]s on a bounded queue
//! ([`SessionSettings::event_queue`]); the host never waits for its reader.
//! When the queue is full, the new events are the ones dropped, and counted
//! ([`SessionStats::dropped_events`]): a reader that sees the count go up
//! has missed some, and catches up from the current state,
//! [`HostSession::viewers`] and [`HostSession::stream_config`].

use std::collections::HashMap;
use std::net::{SocketAddr, SocketAddrV6};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bytes::Bytes;
use thiserror::Error;
use tokio::sync::{mpsc as async_mpsc, watch};
use tokio::task::JoinSet;
use v6cast_media::audio::opus::EncodedAudio;
use v6cast_media::codec::bitrate_range;
use v6cast_media::{Backend, Resolution};
use v6cast_net::fanout::SinkError;
use v6cast_net::{
    DatagramSink, FanOut, NetError, PathSnapshot, Server, ServerConfig, Session, SocketBuffers,
    SubscriberId, SubscriberStats, TransportSettings,
};
use v6cast_protocol::{
    Audience, AudioConfig, AudioOff, ControlMessage, FrameRate, Preset, PresetRequest,
    StreamConfig, TelemetryReport,
};

use crate::bitrate_control::{
    BitrateController, BitrateReason, EncoderKind, PathSignal, STALE_REPORT, UPDATE_INTERVAL,
};
use crate::broadcast::{AudioBroadcastStats, AudioBroadcaster, BroadcastStats, VideoBroadcaster};
use crate::clock::SharedClock;
use crate::config::HostConfig;
use crate::error::RuntimeError;
use crate::host_audio::{AudioSetup, HostAudioStats, HostAudioThread};
use crate::host_thread::{
    HostVideoThread, SharedSnapshot, ThreadError, ThreadResult, VideoCommand, VideoSnapshot,
};
use crate::host_video::{HostVideo, HostVideoStats, VideoEvent};
use crate::keyframe_cover::{cover_window_with, KeyframeCover, MIN_COVER_WINDOW};
use crate::source::VideoSource;

/// Time a viewer has to take a `StreamConfig` before it is disconnected.
pub const DEFAULT_CONFIG_TIMEOUT: Duration = Duration::from_millis(250);
/// Events kept for a reader that falls behind.
pub const DEFAULT_EVENT_QUEUE: usize = 64;
/// Longest [`HostSession::stop`]: the video thread's own limit, plus time to
/// close the connections.
pub const SESSION_STOP_TIMEOUT: Duration = Duration::from_secs(3);
/// Shortest time between two [`HostEvent::PresetRequested`] of one viewer.
pub const PRESET_EVENT_INTERVAL: Duration = Duration::from_secs(1);
/// Encoded frames between the video thread and the network.
const VIDEO_QUEUE: usize = 8;
/// Opus packets between the audio thread and the network (320 ms).
const AUDIO_QUEUE: usize = 32;
/// How often the bridge thread looks at the stop flag while no frame comes.
const BRIDGE_POLL: Duration = Duration::from_millis(10);
/// Longest wait, when stopping, for the viewers to be told: the server's
/// connections drain for a few round trips after their close frames.
const CLOSE_WAIT: Duration = Duration::from_millis(500);

/// Wraps a viewer's datagram sink. **Unstable, for tests only**: network
/// emulation (loss, a full buffer); a real session uses the QUIC connection
/// as it is. It may change or go away without notice.
#[doc(hidden)]
pub type SinkWrapper = Arc<dyn Fn(Arc<Session>) -> Arc<dyn DatagramSink> + Send + Sync>;

/// Network settings of a host session.
#[derive(Clone)]
pub struct SessionSettings {
    pub transport: TransportSettings,
    /// See the module docs (slow viewers).
    pub config_timeout: Duration,
    /// Capacity of the event queue (at least 1).
    pub event_queue: usize,
    /// Floor of the window in which a sent IDR answers a keyframe request
    /// ([`crate::keyframe_cover`]); capped at
    /// [`MAX_COVER_WINDOW`](crate::keyframe_cover::MAX_COVER_WINDOW).
    pub min_cover_window: Duration,
    /// Adapt the bitrate to the viewers' paths ([`crate::bitrate_control`])
    /// while no fixed bitrate is set. On by default.
    pub adaptive_bitrate: bool,
    /// Unstable, for tests only (see [`SinkWrapper`]). `None`, the default:
    /// datagrams go straight to the connection.
    #[doc(hidden)]
    pub sink: Option<SinkWrapper>,
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            transport: TransportSettings::default(),
            config_timeout: DEFAULT_CONFIG_TIMEOUT,
            event_queue: DEFAULT_EVENT_QUEUE,
            min_cover_window: MIN_COVER_WINDOW,
            adaptive_bitrate: true,
            sink: None,
        }
    }
}

impl std::fmt::Debug for SessionSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionSettings")
            .field("transport", &self.transport)
            .field("config_timeout", &self.config_timeout)
            .field("event_queue", &self.event_queue)
            .field("min_cover_window", &self.min_cover_window)
            .field("adaptive_bitrate", &self.adaptive_bitrate)
            .field("sink", &self.sink.as_ref().map(|_| "wrapped"))
            .finish()
    }
}

/// A connected viewer: the session id both ends share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ViewerId(pub u64);

impl std::fmt::Display for ViewerId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "viewer {}", self.0)
    }
}

/// Why a viewer left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaveReason {
    /// It closed the connection, or the connection was lost or timed out.
    Disconnected,
    /// It sent a malformed control frame.
    Protocol,
    /// It did not take a `StreamConfig` within the timeout.
    SlowControl,
    /// The host stopped.
    HostStopped,
    /// The host's task for this viewer failed (a panic: a bug in the host).
    /// The viewer was removed and its connection closed; the others go on.
    Failed,
}

/// What happened in the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    ViewerJoined {
        viewer: ViewerId,
        name: String,
        address: SocketAddr,
    },
    ViewerLeft {
        viewer: ViewerId,
        reason: LeaveReason,
    },
    /// A viewer asked for another preset or frame rate. Only the host
    /// changes them (D6): the request is reported, not applied. At most one
    /// per viewer per [`PRESET_EVENT_INTERVAL`] (see the module docs).
    PresetRequested {
        viewer: ViewerId,
        preset: Preset,
        frame_rate: FrameRate,
    },
    /// A new stream starts; every viewer was sent this config.
    StreamStarted(StreamConfig),
    /// No encoder opens for this size; nothing is sent until it changes.
    EncoderUnavailable { size: Resolution, message: String },
    /// The video pipeline ended on its own (the capture closed or failed).
    /// Viewers stay connected, without video.
    VideoEnded { error: Option<String> },
    /// The adaptive control set a new target bitrate.
    BitrateChanged {
        bitrate_bps: u32,
        reason: BitrateReason,
    },
    /// The encoder did not keep up with the frame rate, so the frame rate
    /// (or, at 30 fps, the preset) went down one step (see
    /// [`crate::encoder_load`]). A fixed bitrate ends here, as with
    /// [`HostSession::set_profile`].
    ProfileLowered {
        from: (Preset, FrameRate),
        to: (Preset, FrameRate),
        /// Average time the encoder took per frame.
        encode_time: Duration,
        /// The frame period it had to fit in.
        frame_period: Duration,
    },
    /// The encoder has room again, so a step lowered earlier came back, on
    /// the way to the profile last set with [`HostSession::set_profile`]
    /// (see [`crate::encoder_load`]). A fixed bitrate ends here too.
    ProfileRaised {
        from: (Preset, FrameRate),
        to: (Preset, FrameRate),
        /// Average time the encoder took per new frame at `from`.
        encode_time: Duration,
        /// What a frame was predicted to take at `to`.
        predicted: Duration,
        /// The frame period at `to`.
        frame_period: Duration,
    },
}

/// A viewer as the host sees it.
#[derive(Debug, Clone)]
pub struct ViewerInfo {
    pub id: ViewerId,
    pub name: String,
    pub address: SocketAddr,
    /// When it was added to the fan-out (`None`: still joining).
    pub joined_at: Option<Instant>,
    /// Datagram counters of the fan-out.
    pub sent: Option<SubscriberStats>,
    /// QUIC path counters (RTT, congestion window, losses).
    pub path: PathSnapshot,
    /// The viewer's last `TelemetryReport` and when it came, kept for the
    /// bitrate control.
    pub telemetry: Option<TelemetryReport>,
    pub telemetry_at: Option<Instant>,
    pub keyframe_requests: u64,
    /// Requests an IDR already sent answered (see [`crate::keyframe_cover`]).
    pub covered_requests: u64,
    pub preset_requests: u64,
    /// The viewer's latest `PresetRequest`, also one not reported yet.
    pub preset_request: Option<PresetRequest>,
    /// Messages a viewer has no reason to send (`Hello`, `StreamConfig`...).
    pub ignored_messages: u64,
}

/// Counters since the session started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionStats {
    pub viewers_joined: u64,
    pub viewers_left: u64,
    /// `StreamConfig`s queued, over all viewers.
    pub configs_sent: u64,
    /// Keyframes asked of the video thread (joins, fan-out, requests). An
    /// ask while one is still pending (no IDR went out since) is merged into
    /// it, so this counts commands sent, not reasons to ask.
    pub keyframes_asked: u64,
    /// `KeyframeRequest`s received, over all viewers.
    pub keyframe_requests: u64,
    /// Of those, requests an IDR already sent answered.
    pub covered_requests: u64,
    pub encode_errors: u64,
    /// Events dropped because the reader fell behind.
    pub dropped_events: u64,
    pub broadcast: BroadcastStats,
    /// The backend that encoded the last frame (`None` before the first).
    pub encoder: Option<Backend>,
    /// `AudioConfig`s queued, over all viewers.
    pub audio_configs_sent: u64,
    pub audio: AudioBroadcastStats,
}

/// What [`HostSession::stop`] returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionReport {
    pub stats: SessionStats,
    pub video: HostVideoStats,
    /// The audio thread's counters (zero without audio).
    pub audio: HostAudioStats,
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("video: {0}")]
    Video(#[from] ThreadError),
    #[error("the host session did not stop within {0:?}")]
    DidNotStop(Duration),
}

/// A viewer's sink in the fan-out, possibly wrapped (see [`SinkWrapper`]).
struct ViewerSink(Arc<dyn DatagramSink>);

impl DatagramSink for ViewerSink {
    fn send_space(&self) -> usize {
        self.0.send_space()
    }

    fn send(&self, datagram: Bytes) -> Result<(), SinkError> {
        self.0.send(datagram)
    }

    fn is_closed(&self) -> bool {
        self.0.is_closed()
    }
}

/// A viewer that receives `StreamConfig`s.
struct Registered {
    id: ViewerId,
    session: Arc<Session>,
    sub: SubscriberId,
}

struct Viewer {
    info: ViewerInfo,
    session: Arc<Session>,
    sub: Option<SubscriberId>,
    /// Set when the host disconnected it, so its task reports this reason.
    kicked: Option<LeaveReason>,
    /// When its last `PresetRequested` event went out.
    preset_reported_at: Option<Instant>,
    /// `info.preset_request` came after that event.
    preset_unreported: bool,
}

/// The stream being sent.
#[derive(Debug, Clone, Copy, Default)]
struct Stream {
    config: Option<StreamConfig>,
    /// Counts the streams started, so that a joining viewer can tell one
    /// started while it was being sent the config of the one before.
    generation: u64,
}

struct Shared {
    settings: SessionSettings,
    /// What every viewer is told about the audio; fixed for the session.
    audio: AudioConfig,
    fanout: Arc<FanOut<ViewerSink>>,
    /// Viewers in the fan-out. Its lock orders joins against stream changes:
    /// whoever holds it sees `stream` and the list consistently (see
    /// [`Shared::join`]).
    registry: tokio::sync::Mutex<Vec<Registered>>,
    /// Changed only while holding `registry`.
    stream: Mutex<Stream>,
    viewers: Mutex<HashMap<ViewerId, Viewer>>,
    cover: Mutex<KeyframeCover>,
    stats: Mutex<SessionStats>,
    events: SyncSender<HostEvent>,
    commands: Sender<VideoCommand>,
    /// A keyframe was asked of the video thread and no IDR went out since;
    /// see [`Shared::ask_keyframe`].
    keyframe_pending: AtomicBool,
    /// A bitrate the host fixed; `None`: adaptive (or the preset's default).
    fixed_bitrate: Mutex<Option<u32>>,
    /// How many viewers are in the fan-out; each viewer's task tells its
    /// viewer when it changes ([`ControlMessage::Audience`]).
    audience: watch::Sender<u16>,
    stop: watch::Sender<bool>,
}

/// A poisoned lock only means a panic elsewhere; the data stays usable.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Shared {
    fn emit(&self, event: HostEvent) {
        if let Err(TrySendError::Full(_)) = self.events.try_send(event) {
            lock(&self.stats).dropped_events += 1;
        }
    }

    /// Asks the video thread for an IDR, unless an ask is still pending: the
    /// IDR that answers it answers this one too, as the pump clears the flag
    /// before broadcasting an IDR (whoever asked before that gets it). So a
    /// viewer flooding requests puts one command in the queue, not one per
    /// request.
    fn ask_keyframe(&self) {
        if self.keyframe_pending.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.commands.send(VideoCommand::RequestKeyframe);
        lock(&self.stats).keyframes_asked += 1;
    }

    async fn send_config(
        &self,
        session: &Session,
        config: StreamConfig,
    ) -> Result<(), LeaveReason> {
        write_config(session, config, self.settings.config_timeout).await?;
        lock(&self.stats).configs_sent += 1;
        Ok(())
    }

    /// Disconnects a viewer; its task reports `reason` when it ends.
    fn kick(&self, id: ViewerId, session: &Session, reason: LeaveReason) {
        if let Some(v) = lock(&self.viewers).get_mut(&id) {
            v.kicked.get_or_insert(reason);
        }
        session.close();
    }

    /// A new stream: every viewer gets its config before its first frame.
    async fn announce(&self, config: StreamConfig) {
        let mut registry = self.registry.lock().await;
        {
            let mut stream = lock(&self.stream);
            stream.config = Some(config);
            stream.generation += 1;
        }
        let mut sends = JoinSet::new();
        for r in registry.iter() {
            let (id, session) = (r.id, Arc::clone(&r.session));
            let timeout = self.settings.config_timeout;
            sends.spawn(async move { (id, write_config(&session, config, timeout).await) });
        }
        let mut failed = HashMap::new();
        while let Some(done) = sends.join_next().await {
            match done {
                Ok((_, Ok(()))) => lock(&self.stats).configs_sent += 1,
                Ok((id, Err(reason))) => {
                    failed.insert(id, reason);
                }
                Err(e) => tracing::warn!("a StreamConfig send task failed: {e}"),
            }
        }
        registry.retain(|r| {
            let Some(&reason) = failed.get(&r.id) else {
                return true;
            };
            self.fanout.remove(r.sub);
            if reason == LeaveReason::SlowControl {
                tracing::info!("{}: StreamConfig not taken in time, disconnecting", r.id);
                self.kick(r.id, &r.session, reason);
            }
            // Else the connection is gone: its task sees that and leaves.
            false
        });
        drop(registry);
        self.emit(HostEvent::StreamStarted(config));
    }

    /// Adds a viewer to the fan-out after its `StreamConfig`. The reason to
    /// leave if it did not take the config.
    ///
    /// The config is written before taking the registry lock, so a viewer
    /// that does not read holds up nobody but itself (the lock would
    /// otherwise queue every join and stream change behind its timeout). A
    /// stream that starts meanwhile is announced without this viewer, which
    /// is not registered yet: the generation tells, and the new config is
    /// then written under the lock, before registering. Either way the
    /// viewer is added to the fan-out with the current config queued, and
    /// every later stream change finds it in the registry.
    async fn join(&self, id: ViewerId, session: &Arc<Session>) -> Result<(), LeaveReason> {
        // Fixed for the session, so no ordering against stream changes.
        let audio = ControlMessage::AudioConfig(self.audio);
        let sent = write_control(session, audio, self.settings.config_timeout).await;
        if sent == Err(LeaveReason::SlowControl) {
            self.kick(id, session, LeaveReason::SlowControl);
        }
        sent?;
        lock(&self.stats).audio_configs_sent += 1;
        let written = *lock(&self.stream);
        if let Some(config) = written.config {
            self.join_config(id, session, config).await?;
        }
        let registry = self.registry.lock().await;
        let current = *lock(&self.stream);
        if current.generation != written.generation {
            if let Some(config) = current.config {
                // Rare (a stream change during the write): one more write,
                // under the lock, so no later change can pass it.
                self.join_config(id, session, config).await?;
            }
        }
        self.register(id, session, registry);
        Ok(())
    }

    /// `send_config` for a joining viewer, disconnecting it if it is slow.
    async fn join_config(
        &self,
        id: ViewerId,
        session: &Session,
        config: StreamConfig,
    ) -> Result<(), LeaveReason> {
        let sent = self.send_config(session, config).await;
        if sent == Err(LeaveReason::SlowControl) {
            self.kick(id, session, LeaveReason::SlowControl);
        }
        sent
    }

    /// Adds a viewer that has the current config to the fan-out.
    fn register(
        &self,
        id: ViewerId,
        session: &Arc<Session>,
        mut registry: tokio::sync::MutexGuard<'_, Vec<Registered>>,
    ) {
        let sink: Arc<dyn DatagramSink> = match &self.settings.sink {
            Some(wrap) => wrap(Arc::clone(session)),
            None => Arc::clone(session) as Arc<dyn DatagramSink>,
        };
        let sub = self.fanout.add(Arc::new(ViewerSink(sink)));
        registry.push(Registered {
            id,
            session: Arc::clone(session),
            sub,
        });
        drop(registry);
        if let Some(v) = lock(&self.viewers).get_mut(&id) {
            v.sub = Some(sub);
            v.info.joined_at = Some(Instant::now());
        }
        self.count_audience();
        // The fan-out holds this viewer's video until an IDR.
        self.ask_keyframe();
    }

    async fn leave(&self, id: ViewerId, reason: LeaveReason) {
        self.registry.lock().await.retain(|r| r.id != id);
        self.remove_viewer(id, reason);
    }

    /// The part of [`Shared::leave`] that does not wait. Does nothing for a
    /// viewer already removed.
    fn remove_viewer(&self, id: ViewerId, reason: LeaveReason) {
        let Some(viewer) = lock(&self.viewers).remove(&id) else {
            return;
        };
        if let Some(sub) = viewer.sub {
            self.fanout.remove(sub);
        }
        let reason = viewer.kicked.unwrap_or(reason);
        tracing::info!("{id} left: {reason:?}");
        lock(&self.stats).viewers_left += 1;
        self.count_audience();
        self.emit(HostEvent::ViewerLeft { viewer: id, reason });
    }

    /// Counts the viewers in the fan-out again, for [`Shared::audience`].
    fn count_audience(&self) {
        let count = lock(&self.viewers)
            .values()
            .filter(|v| v.sub.is_some())
            .count();
        let count = u16::try_from(count).unwrap_or(u16::MAX);
        self.audience.send_if_modified(|n| {
            let changed = *n != count;
            *n = count;
            changed
        });
    }

    fn on_control(&self, id: ViewerId, session: &Session, msg: ControlMessage) {
        let now = Instant::now();
        let mut viewers = lock(&self.viewers);
        let Some(viewer) = viewers.get_mut(&id) else {
            return;
        };
        let info = &mut viewer.info;
        match msg {
            ControlMessage::KeyframeRequest(request) => {
                info.keyframe_requests += 1;
                let joined = info.joined_at.unwrap_or(now);
                let window =
                    cover_window_with(session.connection().rtt(), self.settings.min_cover_window);
                let covered = lock(&self.cover).covers(&request, joined, window, now);
                info.covered_requests += u64::from(covered);
                drop(viewers);
                {
                    let mut stats = lock(&self.stats);
                    stats.keyframe_requests += 1;
                    stats.covered_requests += u64::from(covered);
                }
                if covered {
                    tracing::debug!("{id}: keyframe request {request:?} covered by a sent IDR");
                } else {
                    self.ask_keyframe();
                }
            }
            ControlMessage::TelemetryReport(report) => {
                info.telemetry = Some(report);
                info.telemetry_at = Some(now);
            }
            ControlMessage::PresetRequest(request) => {
                info.preset_requests += 1;
                info.preset_request = Some(request);
                tracing::debug!("{id} asks for {request:?}; only the host changes the preset");
                let due = viewer
                    .preset_reported_at
                    .is_none_or(|at| now.saturating_duration_since(at) >= PRESET_EVENT_INTERVAL);
                if due {
                    viewer.preset_reported_at = Some(now);
                    viewer.preset_unreported = false;
                    drop(viewers);
                    self.emit_preset(id, request);
                } else {
                    viewer.preset_unreported = true;
                }
            }
            other => {
                info.ignored_messages += 1;
                tracing::debug!("{id}: ignored control message {other:?}");
            }
        }
    }

    fn emit_preset(&self, viewer: ViewerId, request: PresetRequest) {
        self.emit(HostEvent::PresetRequested {
            viewer,
            preset: request.preset,
            frame_rate: request.frame_rate,
        });
    }

    /// When this viewer's latest `PresetRequest`, held back by the event
    /// limit, is due to be reported.
    fn preset_due_at(&self, id: ViewerId) -> Option<Instant> {
        let viewers = lock(&self.viewers);
        let viewer = viewers.get(&id)?;
        if !viewer.preset_unreported {
            return None;
        }
        viewer
            .preset_reported_at
            .map(|at| at + PRESET_EVENT_INTERVAL)
    }

    /// Reports the latest `PresetRequest` that was held back.
    fn report_held_preset(&self, id: ViewerId) {
        let mut viewers = lock(&self.viewers);
        let Some(viewer) = viewers.get_mut(&id) else {
            return;
        };
        let Some(request) = viewer
            .info
            .preset_request
            .filter(|_| viewer.preset_unreported)
        else {
            return;
        };
        viewer.preset_reported_at = Some(Instant::now());
        viewer.preset_unreported = false;
        drop(viewers);
        self.emit_preset(id, request);
    }
}

/// A running host session. See the module docs.
pub struct HostSession {
    shared: Arc<Shared>,
    runtime: Option<tokio::runtime::Runtime>,
    /// Ends once the server is closed and its connections have drained.
    accept: Option<tokio::task::JoinHandle<()>>,
    bridge: Option<JoinHandle<ThreadResult>>,
    bridge_stop: Arc<AtomicBool>,
    events: Receiver<HostEvent>,
    local_addr: SocketAddrV6,
    socket_buffers: SocketBuffers,
    video: SharedSnapshot,
    audio: Option<HostAudioThread>,
}

impl std::fmt::Debug for HostSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostSession")
            .field("local_addr", &self.local_addr)
            .field("viewers", &self.shared.fanout.len())
            .finish()
    }
}

impl HostSession {
    /// Listens on `config.bind` and starts sending `video`, fed by `source`
    /// on `clock`. Call it from a plain thread: inside an async context it
    /// returns [`RuntimeError::AsyncContext`] (the session owns a runtime,
    /// which cannot be blocked on or dropped there).
    ///
    /// The viewers are told the host sends no audio
    /// ([`AudioOff::Disabled`]); see [`HostSession::start_with_audio`].
    pub fn start(
        config: &HostConfig,
        settings: SessionSettings,
        video: HostVideo,
        source: Box<dyn VideoSource>,
        clock: SharedClock,
    ) -> Result<Self, RuntimeError> {
        let audio = AudioSetup::Off(AudioOff::Disabled);
        Self::start_with_audio(config, settings, video, source, clock, audio)
    }

    /// Like [`HostSession::start`], with the host's audio: sent to every
    /// viewer when it is [`AudioSetup::On`], and announced as off, with the
    /// reason, otherwise. Fails, with nothing started, when the audio
    /// encoder does not open (a bitrate outside 32 to 256 kbit/s).
    pub fn start_with_audio(
        config: &HostConfig,
        settings: SessionSettings,
        video: HostVideo,
        source: Box<dyn VideoSource>,
        clock: SharedClock,
        audio: AudioSetup,
    ) -> Result<Self, RuntimeError> {
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(RuntimeError::AsyncContext);
        }
        config.validate()?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("v6cast-host-net")
            .enable_all()
            .build()?;
        let mut server_config = ServerConfig::new(config.bind, config.token.clone());
        server_config.name = config.peer_name.clone();
        server_config.transport = settings.transport.clone();
        let server = {
            let _inside = runtime.enter();
            Server::bind(server_config)?
        };
        let local_addr = server.local_addr()?;
        let socket_buffers = server.socket_buffers();

        let audio_config = audio.config();
        let (audio_tx, audio_rx) = async_mpsc::channel(AUDIO_QUEUE);
        let audio = match audio {
            AudioSetup::On(audio) => Some(HostAudioThread::spawn(audio, audio_tx)?),
            AudioSetup::Off(_) => None,
        };
        let thread = HostVideoThread::spawn(video, source, clock)?;
        let video = thread.shared_snapshot();
        let (event_tx, events) = mpsc::sync_channel(settings.event_queue.max(1));
        let (stop, stop_rx) = watch::channel(false);
        let shared = Arc::new(Shared {
            settings,
            audio: audio_config,
            fanout: Arc::new(FanOut::new()),
            registry: tokio::sync::Mutex::new(Vec::new()),
            stream: Mutex::new(Stream::default()),
            viewers: Mutex::new(HashMap::new()),
            cover: Mutex::new(KeyframeCover::new()),
            stats: Mutex::new(SessionStats::default()),
            events: event_tx,
            commands: thread.commands(),
            keyframe_pending: AtomicBool::new(false),
            fixed_bitrate: Mutex::new(None),
            audience: watch::channel(0).0,
            stop,
        });

        let (video_tx, video_rx) = async_mpsc::channel(VIDEO_QUEUE);
        let bridge_stop = Arc::new(AtomicBool::new(false));
        let bridge = {
            let (shared, flag) = (Arc::clone(&shared), Arc::clone(&bridge_stop));
            std::thread::Builder::new()
                .name("v6cast-host-bridge".into())
                .spawn(move || bridge(thread, video_tx, flag, shared))?
        };
        runtime.spawn(pump(Arc::clone(&shared), video_rx));
        runtime.spawn(pump_audio(Arc::clone(&shared), audio_rx));
        if shared.settings.adaptive_bitrate {
            runtime.spawn(adapt_bitrate(Arc::clone(&shared), shared.stop.subscribe()));
        }
        let accept = runtime.spawn(accept(Arc::clone(&shared), server, stop_rx));
        Ok(Self {
            shared,
            runtime: Some(runtime),
            accept: Some(accept),
            bridge: Some(bridge),
            bridge_stop,
            events,
            local_addr,
            socket_buffers,
            video,
            audio,
        })
    }

    /// Where viewers connect (the bound port, also when 0 was asked for).
    pub fn local_addr(&self) -> SocketAddrV6 {
        self.local_addr
    }

    /// The UDP socket's buffers, as the system gave them.
    pub fn socket_buffers(&self) -> SocketBuffers {
        self.socket_buffers
    }

    pub fn events(&self) -> &Receiver<HostEvent> {
        &self.events
    }

    /// Changes the preset and frame rate of the stream; only the host does
    /// (D6). The pipeline rebuilds the encoder when the new frames come, and
    /// every viewer is sent the new `StreamConfig` before the new stream's
    /// first frame, an IDR.
    /// A fixed bitrate ends here: the new profile starts at its preset's
    /// default, then adapts.
    pub fn set_profile(&self, preset: Preset, frame_rate: FrameRate) {
        *lock(&self.shared.fixed_bitrate) = None;
        let _ = self
            .shared
            .commands
            .send(VideoCommand::SetProfile(preset, frame_rate));
    }

    /// Fixes the stream's bitrate in bit/s, which turns the adaptive control
    /// off; `None` turns it back on, from the preset's default (or just goes
    /// back to the default when [`SessionSettings::adaptive_bitrate`] is
    /// off). A fixed bitrate holds until the preset or frame rate changes.
    pub fn set_bitrate(&self, bps: Option<u32>) {
        let bps = bps.filter(|&b| b > 0);
        *lock(&self.shared.fixed_bitrate) = bps;
        let _ = self.shared.commands.send(VideoCommand::SetBitrate(bps));
    }

    /// The bitrate the host fixed, if any.
    pub fn fixed_bitrate(&self) -> Option<u32> {
        *lock(&self.shared.fixed_bitrate)
    }

    /// The video pipeline's counters and bitrate, as of its last tick.
    pub fn video_snapshot(&self) -> VideoSnapshot {
        *lock(&self.video)
    }

    /// Asks for an IDR for everyone, within the keyframe spacing.
    pub fn request_keyframe(&self) {
        self.shared.ask_keyframe();
    }

    /// What the viewers are told about the audio.
    pub fn audio_config(&self) -> AudioConfig {
        self.shared.audio
    }

    /// The audio thread's counters (zero without audio).
    pub fn audio_stats(&self) -> HostAudioStats {
        self.audio
            .as_ref()
            .map_or_else(HostAudioStats::default, HostAudioThread::stats)
    }

    /// The stream being sent, if one started.
    pub fn stream_config(&self) -> Option<StreamConfig> {
        lock(&self.shared.stream).config
    }

    /// Viewers connected now, by id.
    pub fn viewers(&self) -> Vec<ViewerInfo> {
        let viewers = lock(&self.shared.viewers);
        let mut out: Vec<ViewerInfo> = viewers
            .values()
            .map(|v| {
                let mut info = v.info.clone();
                info.sent = v.sub.and_then(|s| self.shared.fanout.stats(s));
                info.path = PathSnapshot::of(v.session.connection());
                info
            })
            .collect();
        out.sort_by_key(|v| v.id);
        out
    }

    pub fn stats(&self) -> SessionStats {
        *lock(&self.shared.stats)
    }

    /// Stops within [`SESSION_STOP_TIMEOUT`]. See [`HostSession::stop_within`].
    pub fn stop(self) -> Result<SessionReport, SessionError> {
        self.stop_within(SESSION_STOP_TIMEOUT)
    }

    /// Stops the video thread, disconnects every viewer and shuts the network
    /// down. Returns the counters, or why the video side failed or did not
    /// stop in time (the network is shut down either way).
    pub fn stop_within(mut self, timeout: Duration) -> Result<SessionReport, SessionError> {
        self.shutdown(timeout)
    }

    fn shutdown(&mut self, timeout: Duration) -> Result<SessionReport, SessionError> {
        let deadline = Instant::now() + timeout;
        self.bridge_stop.store(true, Ordering::SeqCst);
        let _ = self.shared.stop.send(true);
        // Within one capture poll (20 ms).
        let audio = self
            .audio
            .take()
            .map_or_else(HostAudioStats::default, HostAudioThread::stop);

        let video = match self.bridge.take() {
            None => Ok(HostVideoStats::default()),
            Some(bridge) => {
                while !bridge.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
                if bridge.is_finished() {
                    bridge.join().unwrap_or(Err(ThreadError::Panicked))
                } else {
                    Err(ThreadError::DidNotStop(timeout))
                }
            }
        };

        if let Some(runtime) = self.runtime.take() {
            if tokio::runtime::Handle::try_current().is_ok() {
                // Blocking here would panic: let the runtime end on its own.
                runtime.shutdown_background();
            } else {
                // Until the viewers have been told, not a fixed time: on a
                // starved CPU the close frames can take longer to go out.
                let left = deadline.saturating_duration_since(Instant::now());
                let wait = CLOSE_WAIT.min(left);
                if let Some(accept) = self.accept.take() {
                    runtime.block_on(async move {
                        let _ = tokio::time::timeout(wait, accept).await;
                    });
                }
                runtime.shutdown_timeout(deadline.saturating_duration_since(Instant::now()));
            }
        }
        let stats = *lock(&self.shared.stats);
        match video {
            Ok(video) => Ok(SessionReport {
                stats,
                video,
                audio,
            }),
            Err(ThreadError::DidNotStop(_)) => Err(SessionError::DidNotStop(timeout)),
            Err(e) => Err(SessionError::Video(e)),
        }
    }
}

impl Drop for HostSession {
    fn drop(&mut self) {
        if self.runtime.is_some() {
            let _ = self.shutdown(SESSION_STOP_TIMEOUT);
        }
    }
}

/// Moves encoded video from the video thread to the network, and stops the
/// video thread when asked or when the network side is gone.
fn bridge(
    thread: HostVideoThread,
    to_network: async_mpsc::Sender<VideoEvent>,
    stop: Arc<AtomicBool>,
    shared: Arc<Shared>,
) -> ThreadResult {
    while !stop.load(Ordering::SeqCst) {
        match thread.events().recv_timeout(BRIDGE_POLL) {
            Ok(event) => {
                if to_network.blocking_send(event).is_err() {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let result = thread.stop();
    if !stop.load(Ordering::SeqCst) {
        let error = result.as_ref().err().map(ToString::to_string);
        tracing::warn!("the host video pipeline ended: {error:?}");
        shared.emit(HostEvent::VideoEnded { error });
    }
    result
}

/// Sends what the video thread produces.
async fn pump(shared: Arc<Shared>, mut video: async_mpsc::Receiver<VideoEvent>) {
    let mut broadcaster = VideoBroadcaster::new(Arc::clone(&shared.fanout));
    while let Some(event) = video.recv().await {
        match event {
            VideoEvent::Config(config) => shared.announce(config).await,
            VideoEvent::Frame(frame) => {
                if frame.keyframe {
                    // Before the broadcast: an ask from now on needs another IDR.
                    shared.keyframe_pending.store(false, Ordering::SeqCst);
                }
                match broadcaster.send(&frame) {
                    Ok(sent) => {
                        if sent.keyframe {
                            lock(&shared.cover).on_keyframe_sent(sent.frame_id, Instant::now());
                        }
                        // A viewer waits for an IDR (merged while one is pending).
                        if sent.report.keyframe_wanted {
                            shared.ask_keyframe();
                        }
                    }
                    Err(e) => tracing::warn!("an encoded frame was not sent: {e}"),
                }
                let mut stats = lock(&shared.stats);
                stats.broadcast = broadcaster.stats();
                stats.encoder = Some(frame.backend);
            }
            VideoEvent::EncodeFailed(e) => {
                tracing::debug!("encode failed: {e}");
                lock(&shared.stats).encode_errors += 1;
            }
            VideoEvent::OpenFailed { size, error } => {
                shared.emit(HostEvent::EncoderUnavailable {
                    size,
                    message: error.to_string(),
                });
            }
            VideoEvent::ProfileLowered {
                from,
                to,
                encode_time,
                frame_period,
            } => {
                // The pipeline drops a fixed bitrate with the profile.
                *lock(&shared.fixed_bitrate) = None;
                shared.emit(HostEvent::ProfileLowered {
                    from,
                    to,
                    encode_time,
                    frame_period,
                });
            }
            VideoEvent::ProfileRaised {
                from,
                to,
                encode_time,
                predicted,
                frame_period,
            } => {
                *lock(&shared.fixed_bitrate) = None;
                shared.emit(HostEvent::ProfileRaised {
                    from,
                    to,
                    encode_time,
                    predicted,
                    frame_period,
                });
            }
        }
    }
}

/// Sends what the audio thread encodes, until it stops.
async fn pump_audio(shared: Arc<Shared>, mut audio: async_mpsc::Receiver<EncodedAudio>) {
    let mut broadcaster = AudioBroadcaster::new(Arc::clone(&shared.fanout));
    while let Some(packet) = audio.recv().await {
        if let Err(e) = broadcaster.send(&packet) {
            tracing::debug!("an audio packet was not sent: {e}");
        }
        lock(&shared.stats).audio = broadcaster.stats();
    }
}

/// The audio's bitrate, kept out of the video's budget.
fn audio_reserve(audio: &AudioConfig) -> u32 {
    match audio {
        AudioConfig::Opus(c) => c.bitrate_bps,
        AudioConfig::Off(_) => 0,
    }
}

/// Adapts the bitrate once per [`UPDATE_INTERVAL`] until the session stops.
async fn adapt_bitrate(shared: Arc<Shared>, mut stop: watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(UPDATE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The profile the controller was made for.
    let mut control: Option<((Preset, FrameRate), BitrateController)> = None;
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = stop.wait_for(|stopped| *stopped) => return,
        }
        if lock(&shared.fixed_bitrate).is_some() {
            control = None;
            continue;
        }
        let Some(stream) = lock(&shared.stream).config else {
            continue;
        };
        let profile = (stream.preset, stream.frame_rate);
        if control.as_ref().is_none_or(|(p, _)| *p != profile) {
            // A new profile starts at its default, as the pipeline does. Say
            // so to the pipeline too: a target sent for the old profile just
            // before the change would otherwise stay (a no-op when it did
            // not).
            let mut range = bitrate_range(stream.preset, stream.frame_rate);
            // Video and audio together stay within the preset's maximum.
            range.max_bps = range
                .max_bps
                .saturating_sub(audio_reserve(&shared.audio))
                .max(range.default_bps);
            control = Some((profile, BitrateController::new(range)));
            let _ = shared.commands.send(VideoCommand::SetBitrate(None));
        }
        let Some((_, controller)) = control.as_mut() else {
            continue;
        };
        let now = Instant::now();
        let paths: Vec<PathSignal> = lock(&shared.viewers)
            .values()
            .filter(|v| v.info.joined_at.is_some())
            .filter_map(|v| {
                let at = v.info.telemetry_at?;
                if now.saturating_duration_since(at) > STALE_REPORT {
                    return None;
                }
                let path = PathSnapshot::of(v.session.connection());
                Some(PathSignal {
                    loss_ppm: v.info.telemetry?.loss_ppm,
                    rtt: path.rtt,
                    min_rtt: path.min_rtt,
                })
            })
            .collect();
        let encoder = match lock(&shared.stats).encoder {
            Some(Backend::Software) => EncoderKind::Software,
            _ => EncoderKind::Hardware,
        };
        if let Some(change) = controller.update(now, &paths, encoder) {
            // A fixed bitrate set meanwhile wins.
            if lock(&shared.fixed_bitrate).is_some() {
                continue;
            }
            tracing::info!("bitrate {} bit/s ({:?})", change.bitrate_bps, change.reason);
            let _ = shared
                .commands
                .send(VideoCommand::SetBitrate(Some(change.bitrate_bps)));
            shared.emit(HostEvent::BitrateChanged {
                bitrate_bps: change.bitrate_bps,
                reason: change.reason,
            });
        }
    }
}

/// Accepts authenticated viewers until the session stops.
async fn accept(shared: Arc<Shared>, mut server: Server, mut stop: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            session = server.accept() => match session {
                Some(session) => {
                    tokio::spawn(serve(Arc::clone(&shared), Arc::new(session), shared.stop.subscribe()));
                }
                None => break,
            },
            _ = stop.wait_for(|stopped| *stopped) => break,
        }
    }
    server.close();
    // Until every viewer has been sent its close frame (bounded by stop).
    server.wait_idle().await;
}

/// Queues a `StreamConfig` on a viewer's control stream. Only a viewer that
/// does not take it in time (its control window stays full) is
/// [`LeaveReason::SlowControl`]; a connection that failed or closed
/// meanwhile is [`LeaveReason::Disconnected`].
async fn write_config(
    session: &Session,
    config: StreamConfig,
    timeout: Duration,
) -> Result<(), LeaveReason> {
    write_control(session, ControlMessage::StreamConfig(config), timeout).await
}

/// Queues a control message, as [`write_config`] does.
async fn write_control(
    session: &Session,
    msg: ControlMessage,
    timeout: Duration,
) -> Result<(), LeaveReason> {
    match tokio::time::timeout(timeout, session.send_control(&msg)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(LeaveReason::Disconnected),
        // The write may have waited on a connection that closed meanwhile.
        Err(_elapsed) if session.connection().close_reason().is_some() => {
            Err(LeaveReason::Disconnected)
        }
        Err(_elapsed) => Err(LeaveReason::SlowControl),
    }
}

/// Removes a viewer whose task did not end normally: it panicked, or the
/// runtime dropped it while shutting down. Without it the viewer would stay
/// listed and in the fan-out, its connection open, with no `ViewerLeft`.
struct ViewerGuard {
    shared: Arc<Shared>,
    id: ViewerId,
    session: Arc<Session>,
    /// Cleared once the task has removed the viewer itself.
    armed: bool,
}

impl Drop for ViewerGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let reason = if *self.shared.stop.borrow() {
            LeaveReason::HostStopped
        } else {
            LeaveReason::Failed
        };
        tracing::warn!("{}: its task ended abnormally, removing it", self.id);
        self.session.close();
        let id = self.id;
        // The registry is an async lock; the panic may have happened while
        // it was held, by a part of the task not dropped yet.
        match self.shared.registry.try_lock() {
            Ok(mut registry) => registry.retain(|r| r.id != id),
            Err(_) => {
                if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                    let shared = Arc::clone(&self.shared);
                    runtime.spawn(async move {
                        shared.registry.lock().await.retain(|r| r.id != id);
                    });
                }
                // Else the runtime is going away, the registry with it.
            }
        }
        self.shared.remove_viewer(id, reason);
    }
}

/// One viewer, from join to leave.
async fn serve(shared: Arc<Shared>, session: Arc<Session>, mut stop: watch::Receiver<bool>) {
    let id = ViewerId(session.session_id());
    let mut guard = ViewerGuard {
        shared: Arc::clone(&shared),
        id,
        session: Arc::clone(&session),
        armed: true,
    };
    let info = ViewerInfo {
        id,
        name: session.peer_name().to_owned(),
        address: session.remote_address(),
        joined_at: None,
        sent: None,
        path: PathSnapshot::of(session.connection()),
        telemetry: None,
        telemetry_at: None,
        keyframe_requests: 0,
        covered_requests: 0,
        preset_requests: 0,
        preset_request: None,
        ignored_messages: 0,
    };
    tracing::info!("{id} ({}) connected from {}", info.name, info.address);
    shared.emit(HostEvent::ViewerJoined {
        viewer: id,
        name: info.name.clone(),
        address: info.address,
    });
    lock(&shared.stats).viewers_joined += 1;
    lock(&shared.viewers).insert(
        id,
        Viewer {
            info,
            session: Arc::clone(&session),
            sub: None,
            kicked: None,
            preset_reported_at: None,
            preset_unreported: false,
        },
    );

    // The count this viewer was last told; it is told on joining, then on
    // every change.
    let mut audience = shared.audience.subscribe();
    let mut told = None;
    let reason = match shared.join(id, &session).await {
        Err(reason) => reason,
        Ok(()) => loop {
            // Here, not in the select's branch: its outputs hold a lock guard
            // that cannot be kept across an await.
            //
            // No timeout of its own: a viewer that stopped reading waits here
            // until the next stream change finds it slow, with every other
            // such viewer at once (see `Shared::announce`).
            let viewers = *audience.borrow_and_update();
            if told != Some(viewers) {
                told = Some(viewers);
                let msg = ControlMessage::Audience(Audience { viewers });
                tokio::select! {
                    sent = session.send_control(&msg) => {
                        if sent.is_err() {
                            break LeaveReason::Disconnected;
                        }
                    }
                    _ = stop.wait_for(|stopped| *stopped) => {
                        session.close();
                        break LeaveReason::HostStopped;
                    }
                }
            }
            let held_preset = shared.preset_due_at(id);
            let report_at =
                tokio::time::Instant::from_std(held_preset.unwrap_or_else(Instant::now));
            tokio::select! {
                msg = session.recv_control() => match msg {
                    Ok(msg) => shared.on_control(id, &session, msg),
                    Err(NetError::Protocol(_)) => break LeaveReason::Protocol,
                    Err(_) => break LeaveReason::Disconnected,
                },
                _ = tokio::time::sleep_until(report_at), if held_preset.is_some() => {
                    shared.report_held_preset(id);
                }
                Ok(()) = audience.changed() => {}
                _ = stop.wait_for(|stopped| *stopped) => {
                    session.close();
                    break LeaveReason::HostStopped;
                }
            }
        },
    };
    shared.leave(id, reason).await;
    guard.armed = false;
}
