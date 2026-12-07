//! Sharing this computer's screen, without the drawing: what to share, the
//! start on its own thread, the session and what is measured of it.
//!
//! Starting blocks: on Linux the desktop's sharing dialog waits for the
//! user, and the encoder and the network take a moment. So it runs on a
//! thread of its own, as does stopping; the window never waits, except when
//! it closes (then it waits for the viewers to be told).
//!
//! What is sent is shown on the share screen: the frames the encoder gets
//! are copied, a few per second, and sent to the window as
//! [`Wake::Preview`] events, tagged with the session's number like the
//! pictures of a watched host.

use std::collections::{HashMap, VecDeque};
use std::net::{Ipv6Addr, SocketAddrV6};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use v6cast_media::audio::{window_identity, AudioCapture, AudioPlan};
use v6cast_media::capture::{
    list_sources, CaptureError, CaptureRequest, CaptureSource, CapturedFrame, OutputSize,
    ScreenCapture, SourceEntry, SourceId,
};
use v6cast_media::codec::BackendPreference;
use v6cast_media::{Backend, Resolution};
use v6cast_net::{GroupToken, NetError};
use v6cast_protocol::control::MAX_PEER_NAME_LEN;
use v6cast_protocol::{AudioOff, FrameRate, Preset, StreamConfig};
use v6cast_runtime::host_session::SESSION_STOP_TIMEOUT;
use v6cast_runtime::source::output_for;
use v6cast_runtime::{
    AudioSetup, AutoEncoders, HostConfig, HostEvent, HostSession, HostVideo, LeaveReason,
    RuntimeError, SessionSettings, SharedClock, SystemClock, VideoSource, ViewerId,
};

use crate::invite::Invite;
use crate::prefs::AudioChoice;
use crate::token::Secret;
use crate::watch::{Bitrate, Notify, Wake};

/// How often a frame is copied for the preview.
pub const PREVIEW_EVERY: Duration = Duration::from_millis(100);
/// How many lines the activity list keeps.
pub const ACTIVITY_LINES: usize = 50;
/// How often the address viewers connect to is looked up again.
const ADDRESS_EVERY: Duration = Duration::from_secs(5);
/// The host's name when the user has none.
const FALLBACK_NAME: &str = "v6cast";

/// What the window can offer to share.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sources {
    /// The desktop's sharing dialog asks (Linux): only the kind is chosen
    /// here.
    Dialog,
    /// The monitors and windows, primary monitor first (Windows).
    Listed(Vec<SourceEntry>),
    /// They could not be listed (the system's error is logged).
    Failed,
}

impl Sources {
    /// Asks the system.
    pub fn load() -> Self {
        match list_sources() {
            Ok(list) => Sources::Listed(list),
            Err(CaptureError::Unsupported) => Sources::Dialog,
            Err(e) => {
                crate::log_error("listing the sources", &e);
                Sources::Failed
            }
        }
    }
}

/// What the user picked to share.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choice {
    pub kind: CaptureSource,
    /// The monitor or window of the list; `None` for the primary monitor
    /// or, with the dialog, whatever the user picks there.
    pub id: Option<SourceId>,
}

impl Default for Choice {
    fn default() -> Self {
        Self {
            kind: CaptureSource::Monitor,
            id: None,
        }
    }
}

impl Choice {
    /// Whether `entry` is the one picked (`None` picks the primary monitor).
    pub fn is(&self, entry: &SourceEntry) -> bool {
        match self.id {
            Some(id) => entry.id == id,
            None => entry.kind == CaptureSource::Monitor && entry.primary,
        }
    }

    /// Keeps the choice if it is still listed, else the primary monitor.
    fn still_in(self, sources: &Sources) -> Self {
        match (sources, self.id) {
            (Sources::Listed(list), Some(id)) if !list.iter().any(|e| e.id == id) => {
                Self::default()
            }
            _ => self,
        }
    }
}

/// Everything a session starts with.
#[derive(Clone, Debug)]
pub struct Plan {
    pub choice: Choice,
    pub preset: Preset,
    pub frame_rate: FrameRate,
    pub audio: AudioChoice,
    pub token: Secret,
    /// The name viewers see.
    pub name: String,
    pub port: u16,
}

/// Something to tell the user on the share screen. Translated when drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShareNotice {
    /// Linux built without the `pipewire` feature: no screen capture.
    NeedsPipeWire,
    /// The picked window is gone.
    SourceGone,
    /// The capture did not start (the system's error is logged).
    CaptureFailed,
    /// Another program (another v6cast?) listens on this port.
    PortInUse(u16),
    /// The session did not start (the error is logged).
    Failed,
    /// The capture stopped on its own (the window closed, the desktop
    /// ended the sharing).
    CaptureEnded,
}

/// The name a host sends: the user's, cut to the protocol's limit, or a
/// stand-in when there is none.
pub fn host_name(name: &str) -> String {
    let name = name.trim();
    if name.is_empty() {
        return FALLBACK_NAME.into();
    }
    let mut end = name.len().min(MAX_PEER_NAME_LEN);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    name[..end].to_owned()
}

/// Copies a frame for the preview now and then, and passes every frame on
/// to the encoder unchanged.
struct Tee {
    inner: Box<dyn VideoSource>,
    generation: u64,
    notify: Notify,
    /// The share screen is on view: copies are wanted.
    wanted: Arc<AtomicBool>,
    last: Option<Instant>,
}

impl Tee {
    fn due(&mut self, now: Instant) -> bool {
        if !self.wanted.load(Ordering::Relaxed) {
            return false;
        }
        match self.last {
            Some(last) if now.saturating_duration_since(last) < PREVIEW_EVERY => false,
            _ => {
                self.last = Some(now);
                true
            }
        }
    }
}

impl VideoSource for Tee {
    fn poll(&mut self) -> Result<Option<CapturedFrame>, CaptureError> {
        let frame = self.inner.poll()?;
        if let Some(captured) = &frame {
            if self.due(Instant::now()) {
                (self.notify)(Wake::Preview(self.generation, captured.frame.clone()));
            }
        }
        Ok(frame)
    }

    fn set_output(&mut self, output: OutputSize) {
        self.inner.set_output(output);
    }

    fn set_frame_rate(&mut self, rate: FrameRate) {
        self.inner.set_frame_rate(rate);
    }
}

/// What is being shared, for the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shared {
    pub kind: CaptureSource,
    /// The monitor's device name or the window's title (Windows). Shown on
    /// the screen only: a title can hold personal details.
    pub name: Option<String>,
    pub size: Option<Resolution>,
    /// Windows draws a yellow border around the window (Windows 10).
    pub border: bool,
}

struct Started {
    host: HostSession,
    shared: Shared,
    /// `None`: the user chose no audio.
    audio: Option<AudioPlan>,
    wanted: Arc<AtomicBool>,
}

/// A session starting on its own thread.
pub struct Starting {
    pub generation: u64,
    pub plan: Plan,
    result: Receiver<Result<Started, Option<ShareNotice>>>,
}

impl Starting {
    /// Starts sharing as `plan` says. `notify` wakes the window when the
    /// session starts or fails, and brings it the preview after that.
    pub fn start(plan: Plan, generation: u64, notify: Notify) -> Self {
        let (tx, result) = mpsc::sync_channel(1);
        let thread_plan = plan.clone();
        std::thread::Builder::new()
            .name("v6cast-share".into())
            .spawn(move || {
                let started = start(&thread_plan, generation, Arc::clone(&notify));
                // Gone when the user cancelled: the session is dropped here,
                // which stops it.
                let _ = tx.send(started);
                notify(Wake::Redraw);
            })
            .expect("cannot start a thread");
        Self {
            generation,
            plan,
            result,
        }
    }

    /// The outcome, once there is one. `Err(None)`: the user closed the
    /// desktop's dialog; nothing to say.
    fn poll(&self) -> Option<Result<Started, Option<ShareNotice>>> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                crate::log_error("starting to share", &"the start thread stopped");
                Some(Err(Some(ShareNotice::Failed)))
            }
        }
    }
}

fn start(plan: &Plan, generation: u64, notify: Notify) -> Result<Started, Option<ShareNotice>> {
    let fail = |e: String| {
        crate::log_error("starting to share", &e);
        Some(ShareNotice::Failed)
    };
    let token = GroupToken::new(plan.token.expose()).map_err(|e| fail(e.to_string()))?;
    let mut config = HostConfig::new(plan.port, token, host_name(&plan.name));
    config.source = plan.choice.kind;
    config.preset = plan.preset;
    config.frame_rate = plan.frame_rate;
    config.encoder = BackendPreference::Auto;
    config.validate().map_err(|e| fail(e.to_string()))?;

    let clock: SharedClock = Arc::new(SystemClock);
    let epoch = clock.epoch_now();
    let mut request = CaptureRequest::new(plan.choice.kind, output_for(plan.preset));
    request.epoch = Some(epoch);
    request.source_id = plan.choice.id;
    let capture = ScreenCapture::start(request).map_err(|e| capture_notice(&e))?;
    let info = capture.info();
    let shared = Shared {
        kind: info.source,
        name: info.name.clone(),
        size: info.size,
        border: info.border == Some(true),
    };

    let audio = match plan.audio {
        AudioChoice::Off => None,
        AudioChoice::System => Some(AudioCapture::start_system(epoch)),
        AudioChoice::App => {
            let window = plan.choice.id.and_then(window_identity);
            Some(AudioCapture::start_with_epoch(
                shared.kind,
                window.as_ref(),
                epoch,
            ))
        }
    };
    let audio_plan = audio.as_ref().map(|a| a.plan().clone());
    let audio = audio.map_or(
        AudioSetup::Off(AudioOff::Disabled),
        AudioSetup::from_capture,
    );

    let wanted = Arc::new(AtomicBool::new(true));
    let source = Tee {
        inner: Box::new(capture),
        generation,
        notify,
        wanted: Arc::clone(&wanted),
        last: None,
    };
    let video = HostVideo::new(
        &config,
        epoch,
        Box::new(AutoEncoders(config.encoder)),
        clock.now(),
    );
    let host = HostSession::start_with_audio(
        &config,
        SessionSettings::default(),
        video,
        Box::new(source),
        clock,
        audio,
    )
    .map_err(|e| Some(start_notice(&e, plan.port)))?;
    Ok(Started {
        host,
        shared,
        audio: audio_plan,
        wanted,
    })
}

/// What to tell the user about a capture that did not start; `None` when
/// the user cancelled the desktop's dialog.
fn capture_notice(error: &CaptureError) -> Option<ShareNotice> {
    match error {
        CaptureError::Cancelled => None,
        CaptureError::Unsupported if cfg!(target_os = "linux") => Some(ShareNotice::NeedsPipeWire),
        CaptureError::NoSource(_) => Some(ShareNotice::SourceGone),
        e => {
            crate::log_error("starting the capture", e);
            Some(ShareNotice::CaptureFailed)
        }
    }
}

/// What to tell the user about a session that did not start.
fn start_notice(error: &RuntimeError, port: u16) -> ShareNotice {
    let in_use = |e: &std::io::Error| e.kind() == std::io::ErrorKind::AddrInUse;
    match error {
        RuntimeError::Io(e) | RuntimeError::Net(NetError::Io(e)) if in_use(e) => {
            ShareNotice::PortInUse(port)
        }
        e => {
            crate::log_error("starting to share", e);
            ShareNotice::Failed
        }
    }
}

/// One line of the activity list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Happened {
    Joined(String),
    Left(String, LeaveReason),
    /// A viewer asked for another quality; only the host changes it.
    Asked(String, Preset, FrameRate),
    /// The encoder did not keep up: the quality went down.
    Lowered {
        from: (Preset, FrameRate),
        to: (Preset, FrameRate),
    },
    /// No encoder opens for this size: nothing is sent.
    NoEncoder(Resolution),
}

/// A line of the activity list, with when it happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Activity {
    /// Since the session started.
    pub at: Duration,
    pub what: Happened,
}

/// Frames sent per second, from the session's frame counter.
#[derive(Debug, Default)]
pub struct FrameRateMeter {
    last: Option<(Instant, u64)>,
    fps: Option<f64>,
}

impl FrameRateMeter {
    pub fn update(&mut self, now: Instant, frames: u64) -> Option<f64> {
        match self.last {
            None => self.last = Some((now, frames)),
            Some((at, before)) => {
                let elapsed = now.saturating_duration_since(at).as_secs_f64();
                if elapsed >= 1.0 {
                    self.fps = Some(frames.saturating_sub(before) as f64 / elapsed);
                    self.last = Some((now, frames));
                }
            }
        }
        self.fps
    }
}

/// Figures for the share screen.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShareFigures {
    pub stream: Option<StreamConfig>,
    pub sent_fps: Option<f64>,
    /// Per viewer, measured.
    pub mbits: Option<f64>,
    /// The bitrate the adaptive control aims at.
    pub target_mbits: f64,
    pub encoder: Option<Backend>,
}

/// A viewer as the share screen lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct ViewerRow {
    pub name: String,
    pub rtt: Duration,
    /// Loss the viewer reports, in percent.
    pub loss: Option<f64>,
    /// Still joining: no stream yet.
    pub joining: bool,
}

/// How well a viewer's path carries the stream, from its round trip and
/// loss: three bars, two, or one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Signal {
    Good,
    Fair,
    Poor,
}

impl ViewerRow {
    pub fn signal(&self) -> Signal {
        let rtt = self.rtt.as_millis();
        let loss = self.loss.unwrap_or(0.0);
        if rtt < 100 && loss < 1.0 {
            Signal::Good
        } else if rtt < 250 && loss < 5.0 {
            Signal::Fair
        } else {
            Signal::Poor
        }
    }
}

/// What the session's events tell: the quality sent, and the activity
/// list.
#[derive(Debug)]
pub struct Feed {
    /// The quality being sent.
    pub profile: (Preset, FrameRate),
    /// The quality before the encoder lowered it, to go back to.
    pub lowered_from: Option<(Preset, FrameRate)>,
    pub stream: Option<StreamConfig>,
    /// No encoder opens for the current size.
    pub no_encoder: Option<Resolution>,
    /// Oldest first.
    pub activity: VecDeque<Activity>,
    started_at: Instant,
    names: HashMap<ViewerId, String>,
}

impl Feed {
    pub fn new(profile: (Preset, FrameRate), started_at: Instant) -> Self {
        Self {
            profile,
            lowered_from: None,
            stream: None,
            no_encoder: None,
            activity: VecDeque::new(),
            started_at,
            names: HashMap::new(),
        }
    }

    fn note(&mut self, now: Instant, what: Happened) {
        if self.activity.len() == ACTIVITY_LINES {
            self.activity.pop_front();
        }
        self.activity.push_back(Activity {
            at: now.saturating_duration_since(self.started_at),
            what,
        });
    }

    fn name_of(&self, viewer: ViewerId) -> String {
        self.names
            .get(&viewer)
            .cloned()
            .unwrap_or_else(|| viewer.to_string())
    }

    /// How long the session has run at `now`.
    pub fn running_for(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.started_at)
    }

    /// The user picked another quality.
    pub fn set_profile(&mut self, profile: (Preset, FrameRate)) {
        self.profile = profile;
        self.lowered_from = None;
    }

    /// Takes one event that happened at `now`; `Some` when the capture
    /// ended, with its error.
    pub fn apply(&mut self, now: Instant, event: HostEvent) -> Option<Option<String>> {
        match event {
            HostEvent::ViewerJoined { viewer, name, .. } => {
                self.names.insert(viewer, name.clone());
                self.note(now, Happened::Joined(name));
            }
            HostEvent::ViewerLeft { viewer, reason } => {
                let name = self.name_of(viewer);
                self.names.remove(&viewer);
                self.note(now, Happened::Left(name, reason));
            }
            HostEvent::PresetRequested {
                viewer,
                preset,
                frame_rate,
            } => {
                let name = self.name_of(viewer);
                self.note(now, Happened::Asked(name, preset, frame_rate));
            }
            HostEvent::StreamStarted(config) => {
                self.stream = Some(config);
                self.no_encoder = None;
                self.profile = (config.preset, config.frame_rate);
            }
            HostEvent::EncoderUnavailable { size, .. } => {
                self.no_encoder = Some(size);
                self.note(now, Happened::NoEncoder(size));
            }
            HostEvent::ProfileLowered { from, to, .. } => {
                self.lowered_from.get_or_insert(from);
                self.profile = to;
                self.note(now, Happened::Lowered { from, to });
            }
            HostEvent::BitrateChanged { .. } => {}
            HostEvent::VideoEnded { error } => return Some(error),
        }
        None
    }
}

/// A session being shared.
pub struct Sharing {
    host: Option<HostSession>,
    pub generation: u64,
    pub plan: Plan,
    pub shared: Shared,
    /// `None`: the user chose no audio.
    pub audio: Option<AudioPlan>,
    pub feed: Feed,
    /// A preview picture has arrived.
    pub previewing: bool,
    wanted: Arc<AtomicBool>,
    sent: FrameRateMeter,
    bitrate: Bitrate,
}

impl Sharing {
    fn new(started: Started, plan: Plan, generation: u64) -> Self {
        let mut sharing = Self::without_host(plan, started.shared, started.audio, generation);
        sharing.host = Some(started.host);
        sharing.wanted = started.wanted;
        sharing
    }

    /// A session with no network or capture behind it: the screen can be
    /// drawn and its events applied, nothing is sent. For tests.
    pub fn without_host(
        plan: Plan,
        shared: Shared,
        audio: Option<AudioPlan>,
        generation: u64,
    ) -> Self {
        Self {
            host: None,
            generation,
            feed: Feed::new((plan.preset, plan.frame_rate), Instant::now()),
            plan,
            shared,
            audio,
            previewing: false,
            wanted: Arc::new(AtomicBool::new(false)),
            sent: FrameRateMeter::default(),
            bitrate: Bitrate::default(),
        }
    }

    /// The invite for `addr`, the address viewers connect to.
    pub fn invite(&self, addr: Ipv6Addr) -> Invite {
        Invite::new(
            SocketAddrV6::new(addr, self.port(), 0, 0),
            self.plan.token.clone(),
        )
    }

    /// The UDP port viewers connect to.
    pub fn port(&self) -> u16 {
        self.host
            .as_ref()
            .map_or(self.plan.port, |h| h.local_addr().port())
    }

    /// Whether preview pictures are wanted (the share screen is on view).
    pub fn want_preview(&self, wanted: bool) {
        self.wanted.store(wanted, Ordering::Relaxed);
    }

    /// Takes a preview picture: `true` when it is of this session.
    pub fn on_preview(&mut self, generation: u64) -> bool {
        if generation != self.generation {
            return false;
        }
        self.previewing = true;
        true
    }

    /// Sends another quality to everyone.
    pub fn set_profile(&mut self, preset: Preset, frame_rate: FrameRate) {
        if let Some(host) = &self.host {
            host.set_profile(preset, frame_rate);
        }
        self.feed.set_profile((preset, frame_rate));
    }

    /// Reads the session's events; `Some` when the capture ended, with its
    /// error.
    fn poll(&mut self) -> Option<Option<String>> {
        let events: Vec<HostEvent> = self.host.as_ref()?.events().try_iter().collect();
        let now = Instant::now();
        events
            .into_iter()
            .find_map(|event| self.feed.apply(now, event))
    }

    pub fn figures(&mut self) -> ShareFigures {
        let Some(host) = &self.host else {
            return ShareFigures::default();
        };
        let now = Instant::now();
        let stats = host.stats();
        ShareFigures {
            stream: self.feed.stream,
            sent_fps: self.sent.update(now, stats.broadcast.frames),
            mbits: self.bitrate.update(now, stats.broadcast.bytes),
            target_mbits: f64::from(host.video_snapshot().bitrate_bps) / 1e6,
            encoder: stats.encoder,
        }
    }

    pub fn viewers(&self) -> Vec<ViewerRow> {
        let Some(host) = &self.host else {
            return Vec::new();
        };
        host.viewers()
            .into_iter()
            .map(|v| ViewerRow {
                name: v.name,
                rtt: v.path.rtt,
                loss: v.telemetry.map(|t| f64::from(t.loss_ppm) / 10_000.0),
                joining: v.joined_at.is_none(),
            })
            .collect()
    }

    /// Stops the session and waits for the viewers to be told.
    fn stop_now(&mut self) {
        if let Some(host) = self.host.take() {
            let _ = host.stop_within(SESSION_STOP_TIMEOUT);
        }
    }

    /// Stops the session in the background.
    fn stop(&mut self) {
        if let Some(host) = self.host.take() {
            let _ = std::thread::Builder::new()
                .name("v6cast-stop".into())
                .spawn(move || {
                    let _ = host.stop_within(SESSION_STOP_TIMEOUT);
                });
        }
    }
}

impl Drop for Sharing {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The share screen's state.
pub enum Phase {
    Setup,
    Starting(Starting),
    Sharing(Box<Sharing>),
}

/// The address viewers connect to, looked up now and then: it can change
/// while the session runs.
#[derive(Clone, Debug, Default)]
pub struct Address {
    pub addr: Option<Ipv6Addr>,
    checked: Option<Instant>,
}

impl Address {
    /// Looks it up again if it was not looked up in the last few seconds.
    pub fn refresh(&mut self, now: Instant) {
        if self
            .checked
            .is_some_and(|at| now.saturating_duration_since(at) < ADDRESS_EVERY)
        {
            return;
        }
        self.checked = Some(now);
        let snapshot = v6cast_net::discovery::system_snapshot();
        self.addr = v6cast_net::discovery::select_gua(&snapshot, None).map(|c| c.addr);
    }
}

/// The share screen: what to share, and the session.
pub struct Share {
    pub phase: Phase,
    pub sources: Option<Sources>,
    pub choice: Choice,
    pub notice: Option<ShareNotice>,
    pub address: Address,
    /// The token is shown in full on the invite card.
    pub reveal: bool,
    /// The token of the next session when a new one is made for each: made
    /// before the start, so the invite can be sent before it.
    pub next_token: Secret,
    next_generation: u64,
    notify: Notify,
    /// The preview on the GPU belongs to a session that is over.
    preview_stale: bool,
}

impl Share {
    pub fn new(notify: Notify) -> Self {
        Self {
            phase: Phase::Setup,
            sources: None,
            choice: Choice::default(),
            notice: None,
            address: Address::default(),
            reveal: false,
            next_token: Secret::generate(),
            next_generation: 1,
            notify,
            preview_stale: false,
        }
    }

    /// Lists the monitors and windows (again).
    pub fn load_sources(&mut self) {
        let sources = Sources::load();
        self.choice = self.choice.still_in(&sources);
        self.sources = Some(sources);
    }

    /// Starts sharing; `plan.choice` is the screen's choice.
    pub fn start(&mut self, plan: Plan) {
        if !matches!(self.phase, Phase::Setup) {
            return;
        }
        self.notice = None;
        self.reveal = false;
        let generation = self.next_generation;
        self.next_generation += 1;
        self.phase = Phase::Starting(Starting::start(plan, generation, Arc::clone(&self.notify)));
    }

    /// Back to the setup: cancels a start or stops the session.
    pub fn stop(&mut self) {
        if matches!(self.phase, Phase::Sharing(_)) {
            self.preview_stale = true;
            // Its invites were sent: the next session gets a new token.
            self.next_token = Secret::generate();
        }
        // Dropping a Sharing stops its session in the background.
        self.phase = Phase::Setup;
    }

    /// Stops the session as the application closes, and waits for it, so
    /// the viewers see the host stop rather than time out.
    pub fn shutdown(&mut self) {
        if let Phase::Sharing(sharing) = &mut self.phase {
            sharing.stop_now();
        }
        self.phase = Phase::Setup;
    }

    /// Moves on when the session starts or fails, or the capture ends.
    pub fn poll(&mut self) {
        match &mut self.phase {
            Phase::Setup => {}
            Phase::Starting(starting) => match starting.poll() {
                None => {}
                Some(Ok(started)) => {
                    let sharing = Sharing::new(started, starting.plan.clone(), starting.generation);
                    self.preview_stale = true;
                    self.phase = Phase::Sharing(Box::new(sharing));
                }
                Some(Err(notice)) => {
                    self.notice = notice;
                    self.phase = Phase::Setup;
                }
            },
            Phase::Sharing(sharing) => {
                if let Some(error) = sharing.poll() {
                    if let Some(error) = error {
                        crate::log_error("the capture ended", &error);
                    }
                    self.notice = Some(ShareNotice::CaptureEnded);
                    self.stop();
                }
            }
        }
    }

    /// Takes a preview picture: `true` when it is of the session on and
    /// should be drawn.
    pub fn on_preview(&mut self, generation: u64) -> bool {
        match &mut self.phase {
            Phase::Sharing(s) => s.on_preview(generation),
            _ => false,
        }
    }

    /// Whether the preview on the GPU must be forgotten (once).
    pub fn take_preview_reset(&mut self) -> bool {
        std::mem::take(&mut self.preview_stale)
    }

    pub fn starting(&self) -> bool {
        matches!(self.phase, Phase::Starting(_))
    }

    pub fn sharing(&self) -> Option<&Sharing> {
        match &self.phase {
            Phase::Sharing(s) => Some(s),
            _ => None,
        }
    }

    pub fn sharing_mut(&mut self) -> Option<&mut Sharing> {
        match &mut self.phase {
            Phase::Sharing(s) => Some(s),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use v6cast_media::YuvFrame;

    #[test]
    fn the_host_name_fits_the_protocol() {
        assert_eq!(host_name("  Ana "), "Ana");
        assert_eq!(host_name(""), FALLBACK_NAME);
        assert_eq!(host_name("   "), FALLBACK_NAME);
        let long = "é".repeat(40);
        let cut = host_name(&long);
        assert!(cut.len() <= MAX_PEER_NAME_LEN);
        assert!(cut.chars().all(|c| c == 'é'), "cut on a character");
    }

    fn entry(id: u64, kind: CaptureSource, primary: bool) -> SourceEntry {
        SourceEntry {
            id: SourceId(id),
            kind,
            name: format!("source {id}"),
            size: None,
            primary,
            minimized: false,
        }
    }

    #[test]
    fn no_choice_picks_the_primary_monitor() {
        let primary = entry(1, CaptureSource::Monitor, true);
        let other = entry(2, CaptureSource::Monitor, false);
        let window = entry(3, CaptureSource::Window, false);
        let choice = Choice::default();
        assert!(choice.is(&primary));
        assert!(!choice.is(&other));
        assert!(!choice.is(&window));
        let picked = Choice {
            kind: CaptureSource::Window,
            id: Some(SourceId(3)),
        };
        assert!(picked.is(&window));
        assert!(!picked.is(&primary));
    }

    #[test]
    fn a_window_that_closed_falls_back_to_the_primary_monitor() {
        let picked = Choice {
            kind: CaptureSource::Window,
            id: Some(SourceId(3)),
        };
        let with = Sources::Listed(vec![
            entry(1, CaptureSource::Monitor, true),
            entry(3, CaptureSource::Window, false),
        ]);
        let without = Sources::Listed(vec![entry(1, CaptureSource::Monitor, true)]);
        assert_eq!(picked.still_in(&with), picked);
        assert_eq!(picked.still_in(&without), Choice::default());
        let dialog = Choice {
            kind: CaptureSource::Window,
            id: None,
        };
        assert_eq!(dialog.still_in(&Sources::Dialog), dialog);
    }

    #[test]
    fn capture_errors_read_as_what_to_do() {
        assert_eq!(capture_notice(&CaptureError::Cancelled), None);
        assert_eq!(
            capture_notice(&CaptureError::NoSource("gone".into())),
            Some(ShareNotice::SourceGone)
        );
        let unsupported = capture_notice(&CaptureError::Unsupported);
        if cfg!(target_os = "linux") {
            assert_eq!(unsupported, Some(ShareNotice::NeedsPipeWire));
        } else {
            assert!(matches!(unsupported, Some(ShareNotice::CaptureFailed)));
        }
        let in_use = std::io::Error::from(std::io::ErrorKind::AddrInUse);
        assert_eq!(
            start_notice(&RuntimeError::Net(NetError::Io(in_use)), 47600),
            ShareNotice::PortInUse(47600)
        );
        assert!(matches!(
            start_notice(&RuntimeError::AsyncContext, 47600),
            ShareNotice::Failed
        ));
    }

    /// A source that gives a frame on every poll.
    struct Frames;

    impl VideoSource for Frames {
        fn poll(&mut self) -> Result<Option<CapturedFrame>, CaptureError> {
            Ok(Some(CapturedFrame {
                frame: YuvFrame::black(Resolution::new(64, 36)).unwrap(),
                source_size: Resolution::new(64, 36),
                timestamp_us: 0,
            }))
        }

        fn set_output(&mut self, _: OutputSize) {}
    }

    #[test]
    fn the_preview_gets_a_few_frames_and_the_encoder_all() {
        let copies = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&copies);
        let notify: Notify = Arc::new(move |wake| {
            if let Wake::Preview(generation, _) = wake {
                seen.lock().unwrap().push(generation);
            }
        });
        let wanted = Arc::new(AtomicBool::new(true));
        let mut tee = Tee {
            inner: Box::new(Frames),
            generation: 7,
            notify,
            wanted: Arc::clone(&wanted),
            last: None,
        };
        for _ in 0..10 {
            assert!(tee.poll().unwrap().is_some(), "every frame goes on");
        }
        assert_eq!(*copies.lock().unwrap(), vec![7], "one copy per interval");
        tee.last = Some(Instant::now() - PREVIEW_EVERY);
        tee.poll().unwrap();
        assert_eq!(copies.lock().unwrap().len(), 2);
        wanted.store(false, Ordering::Relaxed);
        tee.last = None;
        tee.poll().unwrap();
        assert_eq!(copies.lock().unwrap().len(), 2, "none when not on view");
    }

    #[test]
    fn the_sent_rate_is_measured_over_a_second() {
        let start = Instant::now();
        let mut meter = FrameRateMeter::default();
        assert_eq!(meter.update(start, 100), None);
        assert_eq!(meter.update(start + Duration::from_millis(400), 124), None);
        let fps = meter.update(start + Duration::from_secs(1), 160).unwrap();
        assert!((fps - 60.0).abs() < 1e-9, "{fps}");
    }

    fn quiet() -> Notify {
        Arc::new(|_| {})
    }

    fn joined(id: u64, name: &str) -> HostEvent {
        HostEvent::ViewerJoined {
            viewer: ViewerId(id),
            name: name.into(),
            address: "[2001:db8::2]:50000".parse().unwrap(),
        }
    }

    #[test]
    fn the_feed_names_viewers_and_keeps_the_last_lines() {
        let start = Instant::now();
        let mut feed = Feed::new((Preset::P1080, FrameRate::Fps60), start);
        let later = start + Duration::from_secs(5);
        assert_eq!(feed.apply(later, joined(1, "Ana")), None);
        let left = HostEvent::ViewerLeft {
            viewer: ViewerId(1),
            reason: LeaveReason::Disconnected,
        };
        feed.apply(later, left);
        let asked = HostEvent::PresetRequested {
            viewer: ViewerId(9),
            preset: Preset::P720,
            frame_rate: FrameRate::Fps30,
        };
        feed.apply(later, asked);
        let lines: Vec<_> = feed.activity.iter().map(|a| a.what.clone()).collect();
        assert_eq!(
            lines,
            vec![
                Happened::Joined("Ana".into()),
                Happened::Left("Ana".into(), LeaveReason::Disconnected),
                Happened::Asked("viewer 9".into(), Preset::P720, FrameRate::Fps30),
            ]
        );
        assert_eq!(feed.activity[0].at, Duration::from_secs(5));
        for i in 0..(ACTIVITY_LINES as u64 + 5) {
            feed.apply(later, joined(i + 10, "Alex"));
        }
        assert_eq!(feed.activity.len(), ACTIVITY_LINES);
    }

    #[test]
    fn the_feed_follows_the_quality_and_remembers_the_one_lowered_from() {
        let start = Instant::now();
        let mut feed = Feed::new((Preset::P1440, FrameRate::Fps60), start);
        let lowered = |from, to| HostEvent::ProfileLowered {
            from,
            to,
            encode_time: Duration::from_millis(20),
            frame_period: Duration::from_micros(16_667),
        };
        let p1440 = (Preset::P1440, FrameRate::Fps60);
        let p1080 = (Preset::P1080, FrameRate::Fps60);
        let p720 = (Preset::P720, FrameRate::Fps60);
        feed.apply(start, lowered(p1440, p1080));
        feed.apply(start, lowered(p1080, p720));
        assert_eq!(feed.profile, p720);
        assert_eq!(feed.lowered_from, Some(p1440), "the first, not the last");
        feed.set_profile(p1440);
        assert_eq!(feed.lowered_from, None);
        let size = Resolution::new(2560, 1440);
        feed.apply(
            start,
            HostEvent::EncoderUnavailable {
                size,
                message: "no".into(),
            },
        );
        assert_eq!(feed.no_encoder, Some(size));
        assert_eq!(
            feed.apply(start, HostEvent::VideoEnded { error: None }),
            Some(None),
            "the capture ended"
        );
    }

    #[test]
    fn the_signal_follows_the_round_trip_and_the_loss() {
        let row = |ms, loss| ViewerRow {
            name: "Ana".into(),
            rtt: Duration::from_millis(ms),
            loss,
            joining: false,
        };
        assert_eq!(row(38, Some(0.1)).signal(), Signal::Good);
        assert_eq!(row(38, None).signal(), Signal::Good, "no report yet");
        assert_eq!(row(112, Some(1.8)).signal(), Signal::Fair);
        assert_eq!(row(38, Some(2.0)).signal(), Signal::Fair);
        assert_eq!(row(300, Some(0.0)).signal(), Signal::Poor);
        assert_eq!(row(50, Some(8.0)).signal(), Signal::Poor);
    }

    #[test]
    fn the_next_session_gets_a_new_token_once_one_ran() {
        let mut share = Share::new(quiet());
        let first = share.next_token.clone();
        share.stop();
        assert_eq!(
            share.next_token, first,
            "nothing ran: the invite still holds"
        );
        let plan = Plan {
            choice: Choice::default(),
            preset: Preset::P1080,
            frame_rate: FrameRate::Fps60,
            audio: AudioChoice::Off,
            token: first.clone(),
            name: "Ana".into(),
            port: 47600,
        };
        let shared = Shared {
            kind: CaptureSource::Monitor,
            name: None,
            size: None,
            border: false,
        };
        let sharing = Sharing::without_host(plan, shared, None, 1);
        share.phase = Phase::Sharing(Box::new(sharing));
        share.stop();
        assert_ne!(share.next_token, first, "a new one after a session");
        assert!(share.take_preview_reset());
    }

    #[test]
    fn a_new_share_waits_for_the_user() {
        let mut share = Share::new(quiet());
        share.poll();
        assert!(matches!(share.phase, Phase::Setup));
        assert!(share.sharing().is_none());
        assert!(!share.starting());
        assert!(!share.take_preview_reset());
        share.stop();
        share.shutdown();
        assert!(matches!(share.phase, Phase::Setup));
    }
}
