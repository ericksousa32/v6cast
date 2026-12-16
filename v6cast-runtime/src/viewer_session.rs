//! The viewer's network session: connect to a host, receive its stream,
//! decode it and keep the newest picture for the renderer.
//!
//! ```text
//! QUIC datagrams -> telemetry -> reassembler -> FrameGate -> decode thread -> Pictures
//!                                                  |               |
//! control stream <- KeyframeRequest <--------------+<-- failed ----+
//!                <- TelemetryReport (every telemetry_interval)
//!                -> StreamConfig (reported as ViewerEvent::StreamStarted)
//! ```
//!
//! [`ViewerSession::connect`] connects and authenticates on its own tokio
//! runtime, then returns; like the host session it is a plain blocking API,
//! for a thread that is not inside an async context.
//!
//! * **Frames.** Datagrams are reassembled into frames; the
//!   [`FrameGate`] passes those the decoder can use and asks the host for an
//!   IDR after a gap (see [`crate::frame_gate`]). A frame the decode queue
//!   has no room for is lost the same way: the network side never waits for
//!   the decoder.
//! * **Stream changes.** A `StreamConfig` is kept
//!   ([`ViewerSession::stream_config`]) and reported. The decoder does not
//!   need it (it reads the size from the SPS), so an IDR that overtakes its
//!   config, or old-size frames read after it, are fine: each [`Picture`](crate::Picture)
//!   says its own size.
//! * **Telemetry.** RTT, jitter, loss and bandwidth go to the host every
//!   `ViewerConfig::telemetry_interval`, for its bitrate control.
//! * **Presets.** [`ViewerSession::request_preset`] asks the host for another
//!   preset or frame rate; only the host decides (D6).
//! * **Control messages to the host** are written by their own task from a
//!   small queue, so a full control stream never holds up the datagrams. A
//!   request that finds the queue full is dropped: the gate asks again, the
//!   next telemetry report replaces the last.
//! * **Ending.** The session ends when the host closes it, the connection is
//!   lost, the host breaks the protocol, the decode thread dies, or on
//!   [`ViewerSession::stop`]; one [`ViewerEvent::Ended`] says why (none for
//!   a stop). Dropping the session stops it.
//! * **Audio.** The host's `AudioConfig` is kept
//!   ([`ViewerSession::audio_config`]) and reported as
//!   [`ViewerEvent::AudioAnnounced`]. With an [`AudioOutput`]
//!   ([`ViewerSession::connect_with_audio`]) Opus audio is played through
//!   it ([`crate::viewer_audio`]): the output is started off the network
//!   task when the host announces it, reported as
//!   [`ViewerEvent::AudioStarted`] or [`ViewerEvent::AudioUnavailable`], and
//!   audio frames go to its jitter buffer. Without one they are counted and
//!   dropped. [`ViewerSession::set_audio_muted`] mutes it.

use std::future::Future;
use std::net::SocketAddrV6;
use std::sync::mpsc::{self as std_mpsc, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::{mpsc, watch};
use v6cast_media::audio::opus::OpusDecoder;
use v6cast_media::VideoDecoder;
use v6cast_net::ReceiverTelemetry;
use v6cast_net::{
    close_code, Client, ClientConfig, NetError, Session, SocketBuffers, TransportSettings,
};
use v6cast_protocol::{
    AudioConfig, ControlMessage, Frame, FrameRate, KeyframeRequest, MediaKind, OpusConfig, Preset,
    PresetRequest, Push, Reassembler, ReassemblyConfig, ReassemblyStats, StreamConfig,
};

use crate::config::ViewerConfig;
use crate::error::RuntimeError;
use crate::frame_gate::{FrameGate, GateStats};
use crate::viewer_audio::{
    playable, AudioOutput, AudioPlayStats, AudioQueue, HeardAudio, OutputGuard, Playout, Volume,
    DEFAULT_AUDIO_DELAY,
};
use crate::viewer_video::{
    DecodeStats, DecodeThreadError, Pictures, ReceivedFrame, ViewerVideoThread,
};

/// Longest wait for the host to answer and accept the token.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Events kept for a reader that falls behind.
pub const DEFAULT_VIEWER_EVENT_QUEUE: usize = 64;
/// Longest [`ViewerSession::stop`].
pub const VIEWER_STOP_TIMEOUT: Duration = Duration::from_secs(3);
/// Control messages waiting to be written to the host.
const CONTROL_QUEUE: usize = 16;
/// Decode failures waiting for the network task.
const FAILURE_QUEUE: usize = 16;

/// Network settings of a viewer.
#[derive(Debug, Clone)]
pub struct ViewerSettings {
    pub transport: TransportSettings,
    pub connect_timeout: Duration,
    /// Capacity of the event queue (at least 1).
    pub event_queue: usize,
    pub reassembly: ReassemblyConfig,
    /// Audio buffered before playing, against the network's jitter.
    pub audio_delay: Duration,
    /// Start with the audio muted.
    pub start_muted: bool,
    /// The audio's gain at the start, from 0 to 1.
    pub start_gain: f32,
}

impl Default for ViewerSettings {
    fn default() -> Self {
        Self {
            transport: TransportSettings::default(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            event_queue: DEFAULT_VIEWER_EVENT_QUEUE,
            reassembly: ReassemblyConfig::default(),
            audio_delay: DEFAULT_AUDIO_DELAY,
            start_muted: false,
            start_gain: 1.0,
        }
    }
}

/// Why a session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// The host closed the connection: it stopped, or it disconnected this
    /// viewer (for one, because it did not read its control stream).
    HostClosed,
    /// The connection was lost or timed out.
    Disconnected,
    /// The host sent a malformed control frame, or said this viewer did.
    Protocol,
    /// The decode thread ended on its own (a panic: a bug in the decoder).
    DecoderFailed,
    /// [`ViewerSession::stop`] or a drop.
    Stopped,
}

/// What happened in the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerEvent {
    /// The host announced the stream it sends (a new size, preset or rate).
    StreamStarted(StreamConfig),
    /// The host said what audio it sends, or why it sends none.
    AudioAnnounced(AudioConfig),
    /// The host's audio plays through this output (`PipeWire`, `WASAPI`).
    AudioStarted(String),
    /// The host's audio cannot be played here, and why; the session goes
    /// on without it.
    AudioUnavailable(String),
    /// How many viewers watch the host, this one included: sent on joining
    /// and whenever someone joins or leaves.
    Audience(u16),
    /// The session ended; nothing more comes. Not sent for a stop.
    Ended(EndReason),
}

/// Counters since the session started.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewerStats {
    /// The QUIC round trip time to the host, as last measured.
    pub rtt: Duration,
    pub datagrams: u64,
    pub bytes: u64,
    /// Video frames reassembled.
    pub frames: u64,
    /// Audio frames received.
    pub audio_frames: u64,
    /// The audio's playback (zero without an output or before the host's
    /// audio).
    pub audio: AudioPlayStats,
    pub audio_muted: bool,
    /// Frames passed by the gate that the decode queue had no room for.
    pub queue_drops: u64,
    pub configs: u64,
    /// Messages a host has no reason to send.
    pub ignored_messages: u64,
    /// `KeyframeRequest`s queued for the host.
    pub keyframe_requests: u64,
    pub telemetry_reports: u64,
    pub preset_requests: u64,
    /// Control messages dropped because the control queue was full.
    pub control_drops: u64,
    /// Events dropped because the reader fell behind.
    pub dropped_events: u64,
    pub reassembly: ReassemblyStats,
    pub gate: GateStats,
    pub decode: DecodeStats,
}

/// What [`ViewerSession::stop`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewerReport {
    pub stats: ViewerStats,
    /// Why the session ended, if it ended before the stop.
    pub ended: Option<EndReason>,
}

/// A poisoned lock only means a panic elsewhere; the data stays usable.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// What the network task needs of a connection: [`Session`] in a real
/// session, an in-memory link in the tests. The receive methods must be
/// cancel-safe (they run in `tokio::select!`).
pub(crate) trait Link: Send + Sync + 'static {
    fn recv_datagram(&self) -> impl Future<Output = Result<Bytes, NetError>> + Send;
    fn recv_control(&self) -> impl Future<Output = Result<ControlMessage, NetError>> + Send;
    fn send_control(
        &self,
        msg: ControlMessage,
    ) -> impl Future<Output = Result<(), NetError>> + Send;
    fn rtt(&self) -> Duration;
    fn close(&self);
}

impl Link for Session {
    // Cancel-safe: quinn keeps an unread datagram queued.
    async fn recv_datagram(&self) -> Result<Bytes, NetError> {
        Session::recv_datagram(self).await
    }

    // Cancel-safe, see `Session::recv_control`.
    async fn recv_control(&self) -> Result<ControlMessage, NetError> {
        Session::recv_control(self).await
    }

    async fn send_control(&self, msg: ControlMessage) -> Result<(), NetError> {
        Session::send_control(self, &msg).await
    }

    fn rtt(&self) -> Duration {
        self.connection().rtt()
    }

    fn close(&self) {
        Session::close(self);
    }
}

struct Shared {
    stats: Mutex<ViewerStats>,
    stream: Mutex<Option<StreamConfig>>,
    audio: Mutex<Option<AudioConfig>>,
    /// The playing audio's buffer; audio frames go there.
    audio_queue: Mutex<Option<Arc<AudioQueue>>>,
    /// The running output; dropped on shutdown.
    audio_output: Mutex<Option<OutputGuard>>,
    volume: Arc<Volume>,
    ended: Mutex<Option<EndReason>>,
    events: SyncSender<ViewerEvent>,
    control: mpsc::Sender<ControlMessage>,
    stop: watch::Sender<bool>,
}

impl Shared {
    /// The counters, with the audio's.
    fn stats(&self) -> ViewerStats {
        let mut stats = lock(&self.stats).clone();
        if let Some(queue) = lock(&self.audio_queue).as_ref() {
            stats.audio = queue.stats();
        }
        stats.audio_muted = self.volume.muted();
        stats
    }

    fn emit(&self, event: ViewerEvent) {
        if let Err(TrySendError::Full(_)) = self.events.try_send(event) {
            lock(&self.stats).dropped_events += 1;
        }
    }

    /// Queues a control message for the host, without waiting.
    fn queue(&self, msg: ControlMessage) -> bool {
        let sent = self.control.try_send(msg).is_ok();
        if !sent {
            lock(&self.stats).control_drops += 1;
        }
        sent
    }

    fn ask_keyframe(&self, request: KeyframeRequest) {
        if self.queue(ControlMessage::KeyframeRequest(request)) {
            lock(&self.stats).keyframe_requests += 1;
        }
    }
}

/// A connected viewer. See the module docs.
pub struct ViewerSession {
    shared: Arc<Shared>,
    runtime: Option<tokio::runtime::Runtime>,
    task: Option<tokio::task::JoinHandle<()>>,
    video: Option<ViewerVideoThread>,
    pictures: Arc<Pictures>,
    events: Receiver<ViewerEvent>,
    host_name: String,
    session_id: u64,
    socket_buffers: SocketBuffers,
}

impl std::fmt::Debug for ViewerSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewerSession")
            .field("host_name", &self.host_name)
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl ViewerSession {
    /// Connects to `config.host`, authenticates, and starts receiving and
    /// decoding with `decoder` (`v6cast_media::codec::open_decoder` with
    /// `config.decoder` in a real viewer). Call it from a plain thread:
    /// inside an async context it returns [`RuntimeError::AsyncContext`].
    ///
    /// Fails with [`RuntimeError::Net`] when the host cannot be reached or
    /// refuses the token ([`NetError::AuthRejected`]), and with
    /// [`RuntimeError::ConnectTimeout`] when it does not answer in time.
    pub fn connect(
        config: &ViewerConfig,
        settings: ViewerSettings,
        decoder: Box<dyn VideoDecoder>,
    ) -> Result<Self, RuntimeError> {
        Self::connect_inner(config, settings, decoder, None)
    }

    /// Like [`ViewerSession::connect`], playing the host's audio through
    /// `audio` ([`crate::DeviceOutput`] for the default device).
    pub fn connect_with_audio(
        config: &ViewerConfig,
        settings: ViewerSettings,
        decoder: Box<dyn VideoDecoder>,
        audio: Box<dyn AudioOutput>,
    ) -> Result<Self, RuntimeError> {
        Self::connect_inner(config, settings, decoder, Some(audio))
    }

    fn connect_inner(
        config: &ViewerConfig,
        settings: ViewerSettings,
        decoder: Box<dyn VideoDecoder>,
        audio: Option<Box<dyn AudioOutput>>,
    ) -> Result<Self, RuntimeError> {
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(RuntimeError::AsyncContext);
        }
        config.validate()?;
        let runtime = new_runtime()?;
        let mut client_config = ClientConfig::new(config.token.clone());
        if config.host.ip().is_loopback() {
            // `[::]` cannot reach `[::1]` on every system.
            client_config.bind = SocketAddrV6::new(std::net::Ipv6Addr::LOCALHOST, 0, 0, 0);
        }
        client_config.name = config.peer_name.clone();
        client_config.transport = settings.transport.clone();
        let client = {
            let _inside = runtime.enter();
            Client::new(client_config)?
        };
        let timeout = settings.connect_timeout;
        let session = runtime
            .block_on(async { tokio::time::timeout(timeout, client.connect(config.host)).await })
            .map_err(|_| RuntimeError::ConnectTimeout(timeout))??;
        let host_name = session.peer_name().to_owned();
        let session_id = session.session_id();
        tracing::info!(
            "connected to {host_name} at {} as session {session_id}",
            config.host
        );
        Self::start(
            runtime,
            Arc::new(session),
            Some(client),
            host_name,
            session_id,
            &settings,
            config.telemetry_interval,
            decoder,
            audio,
        )
    }

    /// Starts the network task and the decode thread on `link`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start<L: Link>(
        runtime: tokio::runtime::Runtime,
        link: Arc<L>,
        client: Option<Client>,
        host_name: String,
        session_id: u64,
        settings: &ViewerSettings,
        telemetry_interval: Duration,
        decoder: Box<dyn VideoDecoder>,
        audio_output: Option<Box<dyn AudioOutput>>,
    ) -> Result<Self, RuntimeError> {
        let socket_buffers = client
            .as_ref()
            .map_or_else(SocketBuffers::default, Client::socket_buffers);
        let (failure_tx, failures) = mpsc::channel(FAILURE_QUEUE);
        let (video, frames) = ViewerVideoThread::spawn(
            decoder,
            Box::new(move |frame_id| {
                // Full: failures are already waiting, one is enough.
                let _ = failure_tx.try_send(frame_id);
            }),
        )?;
        let pictures = Arc::clone(video.pictures());
        let (event_tx, events) = std_mpsc::sync_channel(settings.event_queue.max(1));
        let (control, control_rx) = mpsc::channel(CONTROL_QUEUE);
        let (stop, stop_rx) = watch::channel(false);
        let shared = Arc::new(Shared {
            stats: Mutex::new(ViewerStats::default()),
            stream: Mutex::new(None),
            audio: Mutex::new(None),
            audio_queue: Mutex::new(None),
            audio_output: Mutex::new(None),
            volume: {
                let volume = Volume::new(settings.start_muted);
                volume.set_gain(settings.start_gain);
                volume
            },
            ended: Mutex::new(None),
            events: event_tx,
            control,
            stop,
        });
        runtime.spawn(write_control(Arc::clone(&link), control_rx));
        let receiver = Receiving {
            shared: Arc::clone(&shared),
            link,
            frames,
            failures,
            reassembler: Reassembler::new(settings.reassembly),
            telemetry: ReceiverTelemetry::new(),
            gate: FrameGate::new(Instant::now()),
            telemetry_interval,
            audio_output,
            audio_delay: settings.audio_delay,
        };
        let task = runtime.spawn(async move {
            // The client's endpoint lives as long as the task.
            let _client = client;
            receiver.run(stop_rx).await;
        });
        Ok(Self {
            shared,
            runtime: Some(runtime),
            task: Some(task),
            video: Some(video),
            pictures,
            events,
            host_name,
            session_id,
            socket_buffers,
        })
    }

    /// The UDP socket's buffers, as the system gave them (none without a
    /// socket of its own).
    pub fn socket_buffers(&self) -> SocketBuffers {
        self.socket_buffers
    }

    /// The host's name, from its `HelloAck`.
    pub fn host_name(&self) -> &str {
        &self.host_name
    }

    /// The id the host knows this viewer by.
    pub fn session_id(&self) -> u64 {
        self.session_id
    }

    pub fn events(&self) -> &Receiver<ViewerEvent> {
        &self.events
    }

    /// The newest decoded picture, for the renderer.
    pub fn pictures(&self) -> &Arc<Pictures> {
        &self.pictures
    }

    /// The stream the host announced last.
    pub fn stream_config(&self) -> Option<StreamConfig> {
        *lock(&self.shared.stream)
    }

    /// The host's audio, as it announced it (`None` before the announcement).
    pub fn audio_config(&self) -> Option<AudioConfig> {
        *lock(&self.shared.audio)
    }

    /// Why the session ended, once it has.
    pub fn ended(&self) -> Option<EndReason> {
        *lock(&self.shared.ended)
    }

    /// Asks the host for another preset and frame rate. The host decides
    /// (D6); a change arrives as [`ViewerEvent::StreamStarted`].
    pub fn request_preset(&self, preset: Preset, frame_rate: FrameRate) {
        let msg = ControlMessage::PresetRequest(PresetRequest { preset, frame_rate });
        if self.shared.queue(msg) {
            lock(&self.shared.stats).preset_requests += 1;
        }
    }

    pub fn stats(&self) -> ViewerStats {
        let mut stats = self.shared.stats();
        if let Some(video) = &self.video {
            stats.decode = video.stats();
        }
        stats
    }

    /// Mutes or unmutes the audio. Muted audio keeps its place: unmuting
    /// plays what is due then.
    pub fn set_audio_muted(&self, muted: bool) {
        self.shared.volume.set_muted(muted);
    }

    pub fn audio_muted(&self) -> bool {
        self.shared.volume.muted()
    }

    /// Sets the audio's gain, from 0 (silent) to 1 (as the host sends it).
    pub fn set_audio_gain(&self, gain: f32) {
        self.shared.volume.set_gain(gain);
    }

    pub fn audio_gain(&self) -> f32 {
        self.shared.volume.gain()
    }

    /// Which host timestamp the speakers play when, while sound plays (also
    /// muted). Compared with the timestamp of the picture on screen
    /// ([`HeardAudio::lag_us`]), it tells how far the sound lags the
    /// pictures.
    pub fn audio_heard(&self) -> Option<HeardAudio> {
        lock(&self.shared.audio_queue).as_ref()?.heard()
    }

    /// Stops within [`VIEWER_STOP_TIMEOUT`]. See [`ViewerSession::stop_within`].
    pub fn stop(self) -> Result<ViewerReport, DecodeThreadError> {
        self.stop_within(VIEWER_STOP_TIMEOUT)
    }

    /// Closes the connection, stops the network and the decode thread, and
    /// returns the counters, or why the decode thread failed or did not
    /// stop in time (the network is shut down either way).
    pub fn stop_within(mut self, timeout: Duration) -> Result<ViewerReport, DecodeThreadError> {
        self.shutdown(timeout)
    }

    fn shutdown(&mut self, timeout: Duration) -> Result<ViewerReport, DecodeThreadError> {
        let deadline = Instant::now() + timeout;
        let _ = self.shared.stop.send(true);
        if let Some(runtime) = self.runtime.take() {
            if tokio::runtime::Handle::try_current().is_ok() {
                // Blocking here would panic: let the runtime end on its own.
                runtime.shutdown_background();
            } else {
                if let Some(task) = self.task.take() {
                    let left = deadline.saturating_duration_since(Instant::now());
                    runtime.block_on(async move {
                        let _ = tokio::time::timeout(left, task).await;
                    });
                }
                runtime.shutdown_timeout(deadline.saturating_duration_since(Instant::now()));
            }
        }
        // The runtime is gone, so no output is started any more.
        drop(lock(&self.shared.audio_output).take());
        // The task is gone, the frame sender with it: the thread ends.
        let decode = match self.video.take() {
            Some(video) => video.join_within(deadline.saturating_duration_since(Instant::now())),
            None => Ok(DecodeStats::default()),
        };
        let mut stats = self.shared.stats();
        stats.decode = decode?;
        Ok(ViewerReport {
            stats,
            ended: *lock(&self.shared.ended),
        })
    }
}

impl Drop for ViewerSession {
    fn drop(&mut self) {
        if self.runtime.is_some() {
            let _ = self.shutdown(VIEWER_STOP_TIMEOUT);
        }
    }
}

fn new_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("v6cast-viewer-net")
        .enable_all()
        .build()
}

/// Writes queued control messages to the host until the link fails.
async fn write_control<L: Link>(link: Arc<L>, mut queue: mpsc::Receiver<ControlMessage>) {
    while let Some(msg) = queue.recv().await {
        if let Err(e) = link.send_control(msg).await {
            tracing::debug!("control message not sent: {e}");
            break;
        }
    }
}

/// Why the connection ended, from the error that ended it.
fn end_reason(error: &NetError) -> EndReason {
    match error {
        NetError::Protocol(_) => EndReason::Protocol,
        NetError::ClosedByPeer { code } if *code == u64::from(close_code::PROTOCOL_VIOLATION) => {
            EndReason::Protocol
        }
        NetError::ClosedByPeer { .. } | NetError::ControlClosed => EndReason::HostClosed,
        _ => EndReason::Disconnected,
    }
}

/// The network task's state.
struct Receiving<L> {
    shared: Arc<Shared>,
    link: Arc<L>,
    frames: SyncSender<ReceivedFrame>,
    failures: mpsc::Receiver<u32>,
    reassembler: Reassembler,
    telemetry: ReceiverTelemetry,
    gate: FrameGate,
    telemetry_interval: Duration,
    /// Taken when the host announces Opus audio.
    audio_output: Option<Box<dyn AudioOutput>>,
    audio_delay: Duration,
}

impl<L: Link> Receiving<L> {
    async fn run(mut self, mut stop: watch::Receiver<bool>) {
        let mut next_report = tokio::time::Instant::now() + self.telemetry_interval;
        let reason = loop {
            let rtt = self.link.rtt();
            let retry_at = self.gate.retry_at(rtt).map(tokio::time::Instant::from_std);
            let step = tokio::select! {
                biased;
                _ = stop.wait_for(|stopped| *stopped) => Err(EndReason::Stopped),
                msg = self.link.recv_control() => match msg {
                    Ok(msg) => {
                        self.on_control(msg);
                        Ok(())
                    }
                    Err(e) => Err(end_reason(&e)),
                },
                Some(_) = self.failures.recv() => {
                    if let Some(r) = self.gate.mark_lost(Instant::now(), rtt) {
                        self.shared.ask_keyframe(r);
                    }
                    Ok(())
                }
                _ = tokio::time::sleep_until(next_report) => {
                    self.report(rtt);
                    next_report += self.telemetry_interval;
                    Ok(())
                }
                _ = tokio::time::sleep_until(retry_at.unwrap_or(next_report)), if retry_at.is_some() => {
                    if let Some(r) = self.gate.poll(Instant::now(), rtt) {
                        self.shared.ask_keyframe(r);
                    }
                    Ok(())
                }
                datagram = self.link.recv_datagram() => match datagram {
                    Ok(datagram) => self.on_datagram(&datagram, rtt),
                    Err(e) => Err(end_reason(&e)),
                },
            };
            let mut stats = lock(&self.shared.stats);
            stats.rtt = rtt;
            stats.reassembly = self.reassembler.stats();
            stats.gate = self.gate.stats();
            drop(stats);
            if let Err(reason) = step {
                break reason;
            }
        };
        self.link.close();
        if reason == EndReason::Stopped {
            tracing::info!("viewer stopped");
        } else {
            tracing::info!("viewer session ended: {reason:?}");
        }
        *lock(&self.shared.ended) = Some(reason);
        if reason != EndReason::Stopped {
            self.shared.emit(ViewerEvent::Ended(reason));
        }
    }

    fn on_control(&mut self, msg: ControlMessage) {
        match msg {
            ControlMessage::StreamConfig(config) => {
                tracing::info!("stream: {config:?}");
                *lock(&self.shared.stream) = Some(config);
                lock(&self.shared.stats).configs += 1;
                self.shared.emit(ViewerEvent::StreamStarted(config));
            }
            ControlMessage::AudioConfig(config) => {
                tracing::info!("audio: {config:?}");
                *lock(&self.shared.audio) = Some(config);
                self.shared.emit(ViewerEvent::AudioAnnounced(config));
                if let AudioConfig::Opus(opus) = config {
                    self.start_audio(&opus);
                }
            }
            ControlMessage::Audience(audience) => {
                tracing::debug!("{} watching", audience.viewers);
                self.shared.emit(ViewerEvent::Audience(audience.viewers));
            }
            other => {
                tracing::debug!("ignored control message {other:?}");
                lock(&self.shared.stats).ignored_messages += 1;
            }
        }
    }

    /// Starts playing the host's audio, once, if there is an output: the
    /// buffer at once, the output (which may take a while to open) off the
    /// network task.
    fn start_audio(&mut self, opus: &OpusConfig) {
        let Some(mut output) = self.audio_output.take() else {
            return;
        };
        let decoder = playable(opus).and_then(|()| {
            OpusDecoder::new().map_err(|e| format!("the audio decoder did not open: {e}"))
        });
        let decoder = match decoder {
            Ok(decoder) => decoder,
            Err(e) => {
                tracing::warn!("audio not played: {e}");
                self.shared.emit(ViewerEvent::AudioUnavailable(e));
                return;
            }
        };
        let queue = AudioQueue::new(self.audio_delay, Arc::clone(&self.shared.volume));
        *lock(&self.shared.audio_queue) = Some(Arc::clone(&queue));
        let shared = Arc::clone(&self.shared);
        tokio::task::spawn_blocking(move || {
            match output.start(Box::new(Playout::new(queue, decoder))) {
                Ok(guard) => {
                    tracing::info!("audio plays through {}", guard.backend);
                    let backend = guard.backend.clone();
                    *lock(&shared.audio_output) = Some(guard);
                    shared.emit(ViewerEvent::AudioStarted(backend));
                }
                Err(e) => {
                    tracing::warn!("audio not played: {e}");
                    *lock(&shared.audio_queue) = None;
                    shared.emit(ViewerEvent::AudioUnavailable(e));
                }
            }
        });
    }

    fn on_datagram(&mut self, datagram: &[u8], rtt: Duration) -> Result<(), EndReason> {
        let now = Instant::now();
        self.telemetry.on_datagram(datagram, now);
        {
            let mut stats = lock(&self.shared.stats);
            stats.datagrams += 1;
            stats.bytes += datagram.len() as u64;
        }
        match self.reassembler.push_datagram(datagram, now) {
            Push::Complete(frame) => {
                self.telemetry.on_frame(&frame, now);
                self.on_frame(frame, now, rtt)
            }
            Push::Pending | Push::Dropped(_) => Ok(()),
        }
    }

    fn on_frame(&mut self, frame: Frame, now: Instant, rtt: Duration) -> Result<(), EndReason> {
        if frame.kind == MediaKind::Audio {
            lock(&self.shared.stats).audio_frames += 1;
            if let Some(queue) = lock(&self.shared.audio_queue).as_ref() {
                queue.push(frame.timestamp_us, frame.data);
            }
            return Ok(());
        }
        lock(&self.shared.stats).frames += 1;
        let keyframe = frame.flags.is_keyframe();
        let verdict = self.gate.on_frame(frame.frame_id, keyframe, now, rtt);
        if let Some(r) = verdict.request {
            self.shared.ask_keyframe(r);
        }
        if !verdict.decode {
            return Ok(());
        }
        let received = ReceivedFrame {
            frame_id: frame.frame_id,
            keyframe,
            timestamp_us: frame.timestamp_us,
            data: frame.data,
            received_at: now,
        };
        match self.frames.try_send(received) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                lock(&self.shared.stats).queue_drops += 1;
                if let Some(r) = self.gate.mark_lost(now, rtt) {
                    self.shared.ask_keyframe(r);
                }
                Ok(())
            }
            Err(TrySendError::Disconnected(_)) => Err(EndReason::DecoderFailed),
        }
    }

    fn report(&mut self, rtt: Duration) {
        let report = self.telemetry.report(rtt, Instant::now());
        if self.shared.queue(ControlMessage::TelemetryReport(report)) {
            lock(&self.shared.stats).telemetry_reports += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
    use v6cast_media::{Backend, CodecError, Resolution, YuvFrame};
    use v6cast_protocol::{Codec, Fragmenter, HelloAck, MediaFlags, IPV6_SAFE_DATAGRAM};

    use super::*;
    use crate::frame_gate::MIN_RETRY_INTERVAL;
    use crate::viewer_video::Picture;

    const WAIT: Duration = Duration::from_secs(5);

    /// An in-memory connection: the test plays the host.
    struct FakeLink {
        datagrams: tokio::sync::Mutex<UnboundedReceiver<Bytes>>,
        control: tokio::sync::Mutex<UnboundedReceiver<Result<ControlMessage, NetError>>>,
        sent: Mutex<Vec<ControlMessage>>,
        closed: AtomicBool,
    }

    impl Link for FakeLink {
        async fn recv_datagram(&self) -> Result<Bytes, NetError> {
            match self.datagrams.lock().await.recv().await {
                Some(d) => Ok(d),
                None => std::future::pending().await,
            }
        }
        async fn recv_control(&self) -> Result<ControlMessage, NetError> {
            match self.control.lock().await.recv().await {
                Some(m) => m,
                None => std::future::pending().await,
            }
        }
        async fn send_control(&self, msg: ControlMessage) -> Result<(), NetError> {
            self.sent.lock().unwrap().push(msg);
            Ok(())
        }
        fn rtt(&self) -> Duration {
            Duration::from_millis(10)
        }
        fn close(&self) {
            self.closed.store(true, Ordering::SeqCst);
        }
    }

    /// Payload `[n, w/2, h/2]` decodes to a black picture of that size;
    /// `[0xff]` fails.
    struct FakeDecoder;

    impl VideoDecoder for FakeDecoder {
        fn backend(&self) -> Backend {
            Backend::Software
        }
        fn decode(&mut self, au: &[u8]) -> Result<Option<YuvFrame>, CodecError> {
            if au[0] == 0xff {
                return Err(CodecError::Unavailable("fake failure"));
            }
            let size = Resolution::new(u32::from(au[1]) * 2, u32::from(au[2]) * 2);
            Ok(Some(YuvFrame::black(size).unwrap()))
        }
    }

    struct Host {
        datagrams: UnboundedSender<Bytes>,
        control: UnboundedSender<Result<ControlMessage, NetError>>,
        link: Arc<FakeLink>,
        video: Fragmenter,
        audio: Fragmenter,
        ts: u64,
    }

    impl Host {
        /// Fragments of the next video frame; `big` spans several datagrams.
        fn frame(&mut self, keyframe: bool, first: u8, big: bool) -> Vec<Bytes> {
            let mut data = vec![first, 8, 8];
            data.resize(if big { 4000 } else { 100 }, 0);
            let flags = if keyframe {
                MediaFlags::keyframe()
            } else {
                MediaFlags::default()
            };
            self.ts += 33_333;
            self.video
                .fragment(&data, flags, self.ts)
                .unwrap()
                .into_iter()
                .map(Bytes::from)
                .collect()
        }

        fn send(&self, datagrams: &[Bytes]) {
            for d in datagrams {
                self.datagrams.send(d.clone()).unwrap();
            }
        }

        fn send_frame(&mut self, keyframe: bool, first: u8) {
            let d = self.frame(keyframe, first, false);
            self.send(&d);
        }

        fn sent(&self) -> Vec<ControlMessage> {
            self.link.sent.lock().unwrap().clone()
        }

        fn keyframe_requests(&self) -> Vec<KeyframeRequest> {
            self.sent()
                .into_iter()
                .filter_map(|m| match m {
                    ControlMessage::KeyframeRequest(r) => Some(r),
                    _ => None,
                })
                .collect()
        }
    }

    fn start_with(
        telemetry_interval: Duration,
        decoder: Box<dyn VideoDecoder>,
        audio: Option<Box<dyn AudioOutput>>,
    ) -> (ViewerSession, Host) {
        let (datagrams, datagram_rx) = unbounded_channel();
        let (control, control_rx) = unbounded_channel();
        let link = Arc::new(FakeLink {
            datagrams: tokio::sync::Mutex::new(datagram_rx),
            control: tokio::sync::Mutex::new(control_rx),
            sent: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        });
        let viewer = ViewerSession::start(
            new_runtime().unwrap(),
            Arc::clone(&link),
            None,
            "host".into(),
            7,
            &ViewerSettings::default(),
            telemetry_interval,
            decoder,
            audio,
        )
        .unwrap();
        let host = Host {
            datagrams,
            control,
            link,
            video: Fragmenter::new(MediaKind::Video, IPV6_SAFE_DATAGRAM).unwrap(),
            audio: Fragmenter::new(MediaKind::Audio, IPV6_SAFE_DATAGRAM).unwrap(),
            ts: 0,
        };
        (viewer, host)
    }

    fn start() -> (ViewerSession, Host) {
        start_with(Duration::from_secs(60), Box::new(FakeDecoder), None)
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let give_up = Instant::now() + WAIT;
        while !done() {
            assert!(Instant::now() < give_up, "{what}: not within {WAIT:?}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn picture(viewer: &ViewerSession) -> Picture {
        viewer.pictures().wait_timeout(WAIT).expect("a picture")
    }

    fn event(viewer: &ViewerSession) -> ViewerEvent {
        viewer.events().recv_timeout(WAIT).expect("an event")
    }

    const CONFIG: StreamConfig = StreamConfig {
        preset: Preset::P720,
        frame_rate: FrameRate::Fps30,
        width: 1280,
        height: 720,
        codec: Codec::H264,
    };

    #[test]
    fn frames_are_decoded_and_a_lost_one_asks_for_an_idr() {
        let (viewer, mut host) = start();
        assert_eq!((viewer.host_name(), viewer.session_id()), ("host", 7));
        host.send_frame(true, 0);
        assert_eq!(picture(&viewer).frame_id, 0);
        host.send_frame(false, 1);
        let p = picture(&viewer);
        assert_eq!((p.frame_id, p.keyframe), (1, false));
        assert_eq!(p.frame.resolution(), Resolution::new(16, 16));

        // Frame 2 loses a fragment; frame 3 arrives whole: a gap.
        let lossy = host.frame(false, 2, true);
        assert!(lossy.len() > 1);
        host.send(&lossy[1..]);
        host.send_frame(false, 3);
        wait_until("a keyframe request", || {
            !host.keyframe_requests().is_empty()
        });
        assert_eq!(
            host.keyframe_requests(),
            vec![KeyframeRequest {
                last_complete_frame_id: Some(3)
            }]
        );
        // Dropped until the IDR.
        host.send_frame(false, 4);
        host.send_frame(true, 5);
        assert_eq!(picture(&viewer).frame_id, 5);
        let stats = viewer.stop().unwrap().stats;
        assert_eq!(stats.frames, 5);
        assert_eq!((stats.gate.gaps, stats.gate.dropped), (1, 2));
        assert_eq!(stats.keyframe_requests, 1);
        assert_eq!(stats.decode.pictures, 3);
        assert_eq!(stats.reassembly.frames_dropped, 1);
    }

    #[test]
    fn a_frame_the_decoder_fails_on_asks_for_an_idr() {
        let (viewer, mut host) = start();
        host.send_frame(true, 0);
        assert_eq!(picture(&viewer).frame_id, 0);
        host.send_frame(false, 0xff);
        wait_until("a keyframe request", || {
            !host.keyframe_requests().is_empty()
        });
        assert_eq!(
            host.keyframe_requests()[0],
            KeyframeRequest {
                last_complete_frame_id: Some(1)
            }
        );
        host.send_frame(false, 2);
        host.send_frame(true, 3);
        assert_eq!(picture(&viewer).frame_id, 3);
        let stats = viewer.stop().unwrap().stats;
        assert_eq!(stats.decode.errors, 1);
    }

    #[test]
    fn without_any_idr_it_asks_after_the_retry_interval() {
        let (viewer, host) = start();
        let started = Instant::now();
        wait_until("a keyframe request", || {
            !host.keyframe_requests().is_empty()
        });
        assert!(started.elapsed() >= MIN_RETRY_INTERVAL - Duration::from_millis(5));
        assert_eq!(
            host.keyframe_requests()[0],
            KeyframeRequest {
                last_complete_frame_id: None
            }
        );
        drop(viewer);
    }

    #[test]
    fn the_stream_config_is_kept_and_reported() {
        let (viewer, host) = start();
        assert_eq!(viewer.stream_config(), None);
        host.control
            .send(Ok(ControlMessage::StreamConfig(CONFIG)))
            .unwrap();
        assert_eq!(event(&viewer), ViewerEvent::StreamStarted(CONFIG));
        assert_eq!(viewer.stream_config(), Some(CONFIG));
        // Something a host has no reason to send is ignored.
        let ack = HelloAck {
            protocol_version: 1,
            session_id: 1,
            proof: [0; v6cast_protocol::control::PROOF_LEN],
            peer_name: "x".into(),
        };
        host.control
            .send(Ok(ControlMessage::HelloAck(ack)))
            .unwrap();
        wait_until("the ignored message", || {
            viewer.stats().ignored_messages == 1
        });
        assert_eq!(viewer.stats().configs, 1);
        assert_eq!(viewer.ended(), None);
    }

    #[test]
    fn telemetry_goes_to_the_host_periodically() {
        let (viewer, mut host) = start_with(Duration::from_millis(20), Box::new(FakeDecoder), None);
        host.send_frame(true, 0);
        let reports = |host: &Host| {
            host.sent()
                .into_iter()
                .filter_map(|m| match m {
                    ControlMessage::TelemetryReport(r) => Some(r),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        wait_until("two reports", || reports(&host).len() >= 2);
        assert_eq!(reports(&host)[0].rtt_us, 10_000);
        let stats = viewer.stats();
        assert!(stats.telemetry_reports >= 2);
        assert_eq!(stats.rtt, Duration::from_millis(10));
    }

    #[test]
    fn a_preset_request_goes_to_the_host() {
        let (viewer, host) = start();
        viewer.request_preset(Preset::P1440, FrameRate::Fps60);
        wait_until("the request", || !host.sent().is_empty());
        assert_eq!(
            host.sent()[0],
            ControlMessage::PresetRequest(PresetRequest {
                preset: Preset::P1440,
                frame_rate: FrameRate::Fps60
            })
        );
        assert_eq!(viewer.stats().preset_requests, 1);
    }

    #[test]
    fn the_host_closing_ends_the_session_once() {
        let (viewer, host) = start();
        host.control
            .send(Err(NetError::ClosedByPeer {
                code: u64::from(close_code::NORMAL),
            }))
            .unwrap();
        assert_eq!(event(&viewer), ViewerEvent::Ended(EndReason::HostClosed));
        assert_eq!(viewer.ended(), Some(EndReason::HostClosed));
        assert!(host.link.closed.load(Ordering::SeqCst));
        let report = viewer.stop().unwrap();
        assert_eq!(report.ended, Some(EndReason::HostClosed));
    }

    #[test]
    fn a_stop_closes_the_link_without_an_ended_event() {
        let (viewer, mut host) = start();
        host.send_frame(true, 0);
        assert_eq!(picture(&viewer).frame_id, 0);
        let pictures = Arc::clone(viewer.pictures());
        let started = Instant::now();
        let report = viewer.stop().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(report.ended, Some(EndReason::Stopped));
        assert!(host.link.closed.load(Ordering::SeqCst));
        assert!(pictures.is_closed(), "the renderer is told");
    }

    #[test]
    fn the_audio_config_is_kept_and_reported() {
        let (viewer, host) = start();
        assert_eq!(viewer.audio_config(), None);
        let off = AudioConfig::Off(v6cast_protocol::AudioOff::WindowAudioUnavailable);
        host.control
            .send(Ok(ControlMessage::AudioConfig(off)))
            .unwrap();
        assert_eq!(event(&viewer), ViewerEvent::AudioAnnounced(off));
        assert_eq!(viewer.audio_config(), Some(off));
        assert_eq!(viewer.stats().ignored_messages, 0);
    }

    #[test]
    fn audio_frames_are_counted_and_dropped() {
        let (viewer, mut host) = start();
        let audio = host
            .audio
            .fragment(&[1, 2, 3], MediaFlags::default(), 0)
            .unwrap();
        host.send(&audio.into_iter().map(Bytes::from).collect::<Vec<_>>());
        host.send_frame(true, 0);
        assert_eq!(picture(&viewer).frame_id, 0);
        let stats = viewer.stats();
        assert_eq!((stats.audio_frames, stats.frames), (1, 1));
    }

    const OPUS: v6cast_protocol::OpusConfig = v6cast_protocol::OpusConfig {
        sample_rate: 48_000,
        channels: 2,
        frame_us: 10_000,
        bitrate_bps: 128_000,
    };

    /// Opus packets of a loud tone, stamped from 0.
    fn opus_packets(frames: usize) -> Vec<(u64, Vec<u8>)> {
        let mut encoder = v6cast_media::audio::opus::OpusEncoder::new(128_000).unwrap();
        let samples: Vec<f32> = (0..frames * 480)
            .flat_map(|i| {
                let v = 0.5 * (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin();
                [v, v]
            })
            .collect();
        encoder
            .push(&samples, 0)
            .unwrap()
            .into_iter()
            .map(|p| (p.timestamp_us, p.data))
            .collect()
    }

    #[test]
    fn opus_audio_plays_through_the_output() {
        let output = crate::ManualOutput::new();
        let (viewer, mut host) = start_with(
            Duration::from_secs(60),
            Box::new(FakeDecoder),
            Some(Box::new(output.clone())),
        );
        assert!(!viewer.audio_muted());
        host.control
            .send(Ok(ControlMessage::AudioConfig(AudioConfig::Opus(OPUS))))
            .unwrap();
        assert_eq!(
            event(&viewer),
            ViewerEvent::AudioAnnounced(AudioConfig::Opus(OPUS))
        );
        assert_eq!(event(&viewer), ViewerEvent::AudioStarted("manual".into()));
        assert!(output.started());
        let packets = opus_packets(20);
        for (ts, data) in &packets {
            let datagrams = host
                .audio
                .fragment(data, MediaFlags::default(), *ts)
                .unwrap();
            host.send(&datagrams.into_iter().map(Bytes::from).collect::<Vec<_>>());
        }
        wait_until("the packets are buffered", || {
            viewer.stats().audio.packets == 20
        });
        let out = output.pull(9600).unwrap();
        let peak = out.iter().fold(0f32, |p, s| p.max(s.abs()));
        assert!(peak > 0.3, "the tone plays: peak {peak}");
        let stats = viewer.stats();
        assert_eq!(stats.audio_frames, 20);
        // All 20 came before the first pull: the newest 40 ms play.
        assert_eq!(
            (stats.audio.played, stats.audio.stale),
            (4, 16),
            "{:?}",
            stats.audio
        );
        viewer.set_audio_muted(true);
        assert!(viewer.stats().audio_muted);
        assert_eq!(viewer.audio_gain(), 1.0);
        viewer.set_audio_gain(0.25);
        assert_eq!(viewer.audio_gain(), 0.25);
        let report = viewer.stop().unwrap();
        assert_eq!(report.stats.audio.packets, 20);
    }

    #[test]
    fn audio_the_viewer_cannot_play_is_reported_not_fatal() {
        let output = crate::ManualOutput::new();
        let (viewer, mut host) = start_with(
            Duration::from_secs(60),
            Box::new(FakeDecoder),
            Some(Box::new(output.clone())),
        );
        let odd = AudioConfig::Opus(v6cast_protocol::OpusConfig {
            frame_us: 20_000,
            ..OPUS
        });
        host.control
            .send(Ok(ControlMessage::AudioConfig(odd)))
            .unwrap();
        assert_eq!(event(&viewer), ViewerEvent::AudioAnnounced(odd));
        assert!(matches!(event(&viewer), ViewerEvent::AudioUnavailable(_)));
        assert!(!output.started());
        // The video goes on.
        host.send_frame(true, 0);
        assert_eq!(picture(&viewer).frame_id, 0);
    }

    #[test]
    fn a_dead_decoder_ends_the_session() {
        struct Panics;
        impl VideoDecoder for Panics {
            fn backend(&self) -> Backend {
                Backend::Software
            }
            fn decode(&mut self, _: &[u8]) -> Result<Option<YuvFrame>, CodecError> {
                panic!("decoder bug");
            }
        }
        let (viewer, mut host) = start_with(Duration::from_secs(60), Box::new(Panics), None);
        host.send_frame(true, 0);
        wait_until("the decode thread ends", || viewer.pictures().is_closed());
        host.send_frame(false, 1);
        assert_eq!(event(&viewer), ViewerEvent::Ended(EndReason::DecoderFailed));
        assert!(matches!(viewer.stop(), Err(DecodeThreadError::Panicked)));
    }

    #[test]
    fn errors_map_to_end_reasons() {
        let closed = |code: u32| NetError::ClosedByPeer {
            code: u64::from(code),
        };
        assert_eq!(
            end_reason(&closed(close_code::NORMAL)),
            EndReason::HostClosed
        );
        assert_eq!(
            end_reason(&closed(close_code::PROTOCOL_VIOLATION)),
            EndReason::Protocol
        );
        assert_eq!(end_reason(&NetError::ControlClosed), EndReason::HostClosed);
        assert_eq!(
            end_reason(&NetError::Protocol(
                v6cast_protocol::ProtocolError::UnsupportedVersion(9)
            )),
            EndReason::Protocol
        );
        assert_eq!(end_reason(&NetError::AuthTimeout), EndReason::Disconnected);
    }

    #[test]
    fn connect_refuses_an_async_context_and_a_bad_config() {
        let token = v6cast_net::GroupToken::new("a group token for the tests").unwrap();
        let host = SocketAddrV6::new(std::net::Ipv6Addr::LOCALHOST, 9, 0, 0);
        let config = ViewerConfig::new(host, token.clone(), "viewer");
        let rt = new_runtime().unwrap();
        let inside = rt.block_on(async {
            ViewerSession::connect(&config, ViewerSettings::default(), Box::new(FakeDecoder))
        });
        assert!(matches!(inside, Err(RuntimeError::AsyncContext)));
        let zero_port = ViewerConfig::new(
            SocketAddrV6::new(std::net::Ipv6Addr::LOCALHOST, 0, 0, 0),
            token,
            "viewer",
        );
        assert!(matches!(
            ViewerSession::connect(&zero_port, ViewerSettings::default(), Box::new(FakeDecoder)),
            Err(RuntimeError::Config(_))
        ));
    }
}
