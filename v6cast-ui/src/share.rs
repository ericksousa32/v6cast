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
//!
//! On Windows the monitors and windows are listed again every
//! [`SOURCES_EVERY`] on a thread of their own, keeping the order they
//! appeared in. The same thread makes their thumbnails within
//! [`THUMBS_BUDGET`] a round: the picked source and the monitors each time,
//! the other windows every [`THUMBS_EVERY`] ([`thumbs_due`]). The pictures
//! stay in memory only. While sharing, the source can be changed: the new capture
//! opens on a thread (on Linux the desktop's dialog asks again, while the
//! old one goes on) and then replaces the old one under the encoder, which
//! starts a new stream as for a resized window. The viewers stay connected.

use std::collections::{HashMap, VecDeque};
use std::net::{Ipv6Addr, SocketAddrV6};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use v6cast_media::audio::{
    window_audio_supported, window_identity, AudioCapture, AudioChunk, AudioPlan, WindowIdentity,
};
use v6cast_media::capture::{
    list_sources, thumbnail, CaptureError, CaptureRequest, CaptureSource, CapturedFrame,
    MediaEpoch, OutputSize, ScreenCapture, SourceEntry, SourceId, Thumbnail,
};
use v6cast_media::codec::BackendPreference;
use v6cast_media::{Backend, Resolution};
use v6cast_net::discovery::LocalAddress;
use v6cast_net::{GroupToken, NetError};
use v6cast_protocol::control::MAX_PEER_NAME_LEN;
use v6cast_protocol::{AudioOff, FrameRate, Preset, StreamConfig};
use v6cast_runtime::host_session::SESSION_STOP_TIMEOUT;
use v6cast_runtime::source::output_for;
use v6cast_runtime::{
    AudioInput, AudioSetup, AutoEncoders, HostAudio, HostConfig, HostEvent, HostSession, HostVideo,
    LeaveReason, RuntimeError, SessionSettings, SharedClock, SystemClock, VideoSource, ViewerId,
};

use crate::invite::Invite;
use crate::prefs::AudioChoice;
use crate::setup_preview::{self, Closing, SetupPreview, Step};
use crate::sounds::Cue;
use crate::token::Secret;
use crate::watch::{Bitrate, Notify, Wake};

/// How often a frame is copied for the preview.
pub const PREVIEW_EVERY: Duration = Duration::from_millis(100);
/// How many lines the activity list keeps.
pub const ACTIVITY_LINES: usize = 50;
/// How often the monitors and windows are listed again (Windows).
pub const SOURCES_EVERY: Duration = Duration::from_secs(2);
/// The size thumbnails are made at: twice the list's, sharp on a HiDPI
/// screen.
pub const THUMB_SIZE: Resolution = Resolution::new(112, 68);
/// How often a window that is not picked gets a new thumbnail.
pub const THUMBS_EVERY: Duration = Duration::from_secs(6);
/// The time one listing round may spend on thumbnails; the rest waits for
/// the next round.
pub const THUMBS_BUDGET: Duration = Duration::from_millis(150);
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
    /// A new listing, in the order the entries first appeared in `before`:
    /// the monitors as the system gives them (primary first), then the
    /// windows already listed, in their place, then the new ones. The
    /// system lists windows from the front one back, which changes with
    /// every click; the list should not move under the pointer.
    fn in_order_of(self, before: Option<&Sources>) -> Self {
        let (Sources::Listed(new), Some(Sources::Listed(old))) = (&self, before) else {
            return self;
        };
        let window = |e: &&SourceEntry| e.kind == CaptureSource::Window;
        let mut list: Vec<SourceEntry> = new
            .iter()
            .filter(|e| e.kind == CaptureSource::Monitor)
            .cloned()
            .collect();
        list.extend(
            old.iter()
                .filter(window)
                .filter_map(|o| new.iter().find(|n| n.id == o.id && n.kind == o.kind))
                .cloned(),
        );
        list.extend(
            new.iter()
                .filter(window)
                .filter(|n| !old.iter().any(|o| o.id == n.id && o.kind == n.kind))
                .cloned(),
        );
        Sources::Listed(list)
    }

    /// Lists the sources and makes the thumbnails due (see [`thumbs_due`]),
    /// on the listing thread.
    fn load_with_thumbs(made: &HashMap<ThumbKey, Instant>, picked: Choice) -> Listing {
        let sources = Self::load();
        let mut thumbs = Vec::new();
        if let Sources::Listed(list) = &sources {
            let started = Instant::now();
            for entry in thumbs_due(list, made, picked, started) {
                if started.elapsed() >= THUMBS_BUDGET {
                    break;
                }
                // A failure (the source just closed) leaves the drawing, and
                // the next try waits as for a picture.
                let picture = thumbnail(entry, THUMB_SIZE).unwrap_or(None);
                thumbs.push((key_of(entry), picture));
            }
        }
        Listing { sources, thumbs }
    }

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

/// A listed source, for its thumbnail.
pub type ThumbKey = (CaptureSource, SourceId);

fn key_of(entry: &SourceEntry) -> ThumbKey {
    (entry.kind, entry.id)
}

/// A source's last thumbnail.
#[derive(Clone, Debug)]
pub struct Thumb {
    /// `None`: nothing to show (a minimized window, an all-black picture).
    pub picture: Option<Arc<Thumbnail>>,
    /// Changes with each new picture, for the window's textures.
    pub version: u64,
    made: Instant,
}

/// What a listing round brings back.
struct Listing {
    sources: Sources,
    thumbs: Vec<(ThumbKey, Option<Thumbnail>)>,
}

/// The sources to make a thumbnail of, in order: the picked one, the
/// monitors, those that have none yet, then the windows whose picture is
/// older than [`THUMBS_EVERY`], oldest first.
pub fn thumbs_due<'a>(
    list: &'a [SourceEntry],
    made: &HashMap<ThumbKey, Instant>,
    picked: Choice,
    now: Instant,
) -> Vec<&'a SourceEntry> {
    let age = |e: &SourceEntry| {
        made.get(&key_of(e))
            .map(|at| now.saturating_duration_since(*at))
    };
    let rank = |e: &SourceEntry| match age(e) {
        _ if picked.is(e) => Some((0, Duration::ZERO)),
        _ if e.kind == CaptureSource::Monitor => Some((1, Duration::ZERO)),
        None => Some((2, Duration::ZERO)),
        Some(age) if age >= THUMBS_EVERY => Some((3, Duration::MAX - age)),
        Some(_) => None,
    };
    let mut due: Vec<(&SourceEntry, (u8, Duration))> = list
        .iter()
        .filter_map(|e| rank(e).map(|r| (e, r)))
        .collect();
    // Stable: equal ranks keep the list's order.
    due.sort_by_key(|(_, r)| *r);
    due.into_iter().map(|(e, _)| e).collect()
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
    /// Hardware encoding when it works, or the CPU alone.
    pub encoder: BackendPreference,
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
///
/// It also changes the source: a new one sent on `swap` replaces the old
/// one at the next poll, at the size and rate the encoder last asked for.
struct Tee {
    inner: Box<dyn VideoSource>,
    generation: u64,
    notify: Notify,
    /// The share screen is on view: copies are wanted.
    wanted: Arc<AtomicBool>,
    last: Option<Instant>,
    swap: Receiver<Box<dyn VideoSource>>,
    output: OutputSize,
    rate: FrameRate,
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

impl Tee {
    /// Takes the newest source sent on `swap`, if any. The old one is
    /// dropped on a thread of its own: closing a capture can take a moment
    /// (the portal session, the capture thread), and this is the encoder's
    /// thread.
    fn take_swap(&mut self) {
        let Some(mut source) = self.swap.try_iter().last() else {
            return;
        };
        source.set_output(self.output);
        source.set_frame_rate(self.rate);
        let old = std::mem::replace(&mut self.inner, source);
        let _ = std::thread::Builder::new()
            .name("v6cast-old-capture".into())
            .spawn(move || drop(old));
    }
}

impl VideoSource for Tee {
    fn poll(&mut self) -> Result<Option<CapturedFrame>, CaptureError> {
        self.take_swap();
        let frame = self.inner.poll()?;
        if let Some(captured) = &frame {
            if self.due(Instant::now()) {
                (self.notify)(Wake::Preview(self.generation, captured.frame.clone()));
            }
        }
        Ok(frame)
    }

    fn set_output(&mut self, output: OutputSize) {
        self.output = output;
        self.inner.set_output(output);
    }

    fn set_frame_rate(&mut self, rate: FrameRate) {
        self.rate = rate;
        self.inner.set_frame_rate(rate);
    }
}

/// What is being shared, for the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shared {
    pub kind: CaptureSource,
    /// The monitor's model (or device name) or the window's title
    /// (Windows). Shown on the screen only: a title can hold personal
    /// details.
    pub name: Option<String>,
    pub size: Option<Resolution>,
    /// Windows draws a yellow border around the window (Windows 10).
    pub border: bool,
}

impl Shared {
    fn of(capture: &ScreenCapture) -> Self {
        let info = capture.info();
        Self {
            kind: info.source,
            name: info.name.clone(),
            size: info.size,
            border: info.border == Some(true),
        }
    }
}

/// What a running session needs to change its source.
struct Switcher {
    /// The session's media timeline: a new capture's frames go on it.
    epoch: MediaEpoch,
    swap: Sender<Box<dyn VideoSource>>,
    /// The audio's switch, when audio is sent.
    audio: Option<Sender<NewAudio>>,
}

/// An audio capture for the source that takes over: its input, whether it
/// is silent, what it sends, and whether that carries v6cast's own sound.
pub struct NewAudio {
    input: Box<dyn AudioInput>,
    silent: bool,
    plan: AudioPlan,
    echoes: bool,
}

impl NewAudio {
    fn of(capture: AudioCapture) -> Self {
        Self {
            silent: capture.is_silent(),
            plan: capture.plan().clone(),
            echoes: capture.includes_own_output(),
            input: Box::new(capture),
        }
    }
}

/// The session's audio input: the capture that goes with the shared
/// source, replaced when the source changes (see [`Switcher`]).
struct AudioSwitch {
    inner: Box<dyn AudioInput>,
    /// The capture sends nothing: wait instead of asking it.
    silent: bool,
    swap: Receiver<NewAudio>,
}

impl AudioInput for AudioSwitch {
    fn recv_timeout(&mut self, timeout: Duration) -> Option<AudioChunk> {
        if let Some(new) = self.swap.try_iter().last() {
            let old = std::mem::replace(&mut self.inner, new.input);
            self.silent = new.silent;
            // Closing a capture can take a moment: not on the audio thread.
            let _ = std::thread::Builder::new()
                .name("v6cast-old-audio".into())
                .spawn(move || drop(old));
        }
        if self.silent {
            std::thread::sleep(timeout);
            return None;
        }
        self.inner.recv_timeout(timeout)
    }
}

/// The application behind a shared window (Windows), for its audio.
fn window_of(kind: CaptureSource, id: Option<SourceId>) -> Option<WindowIdentity> {
    match kind {
        CaptureSource::Window => id.and_then(window_identity),
        CaptureSource::Monitor => None,
    }
}

/// Whether `current` is already the audio a source of `kind` (and
/// `window`) gets: then a source change keeps it. `own`: a window's own
/// audio can be taken apart here ([`window_audio_supported`]).
fn same_audio(
    kind: CaptureSource,
    window: Option<&WindowIdentity>,
    current: &AudioPlan,
    own: bool,
) -> bool {
    let process = window.and_then(|w| w.process_id).filter(|_| own);
    match (kind, current) {
        (CaptureSource::Monitor, AudioPlan::SystemLoopback) => true,
        (CaptureSource::Window, AudioPlan::Process { process_id }) => process == Some(*process_id),
        (CaptureSource::Window, AudioPlan::SystemLoopback) => process.is_none(),
        _ => false,
    }
}

struct Started {
    host: HostSession,
    shared: Shared,
    /// `None`: the user chose no audio.
    audio: Option<AudioPlan>,
    /// The audio carries v6cast's own sound.
    audio_echoes: bool,
    wanted: Arc<AtomicBool>,
    switcher: Switcher,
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
    /// `after`: the preview's capture, closing; the session's opens once it
    /// is closed.
    pub fn start(plan: Plan, generation: u64, notify: Notify, after: Option<Closing>) -> Self {
        let (tx, result) = mpsc::sync_channel(1);
        let thread_plan = plan.clone();
        std::thread::Builder::new()
            .name("v6cast-share".into())
            .spawn(move || {
                if let Some(after) = after {
                    let _ = after.join();
                }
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
    config.encoder = plan.encoder;
    config.validate().map_err(|e| fail(e.to_string()))?;

    let clock: SharedClock = Arc::new(SystemClock);
    let epoch = clock.epoch_now();
    let mut request = CaptureRequest::new(plan.choice.kind, output_for(plan.preset));
    request.epoch = Some(epoch);
    request.source_id = plan.choice.id;
    let capture = ScreenCapture::start(request).map_err(|e| capture_notice(&e))?;
    let shared = Shared::of(&capture);

    let audio = match plan.audio {
        AudioChoice::Off => None,
        AudioChoice::On => {
            let window = window_of(shared.kind, plan.choice.id);
            Some(AudioCapture::start_auto(
                shared.kind,
                window.as_ref(),
                epoch,
            ))
        }
    };
    let audio_plan = audio.as_ref().map(|a| a.plan().clone());
    let audio_echoes = audio.as_ref().is_some_and(|a| a.includes_own_output());
    // Audio that is on goes through a switch, so it can follow the source;
    // a silent start (no device, no audio here) stays off for the session.
    let (audio, audio_swap) = match audio {
        Some(capture) if !capture.is_silent() => {
            let (tx, swap) = mpsc::channel();
            let input = AudioSwitch {
                inner: Box::new(capture),
                silent: false,
                swap,
            };
            (AudioSetup::On(HostAudio::new(Box::new(input))), Some(tx))
        }
        Some(capture) => (AudioSetup::from_capture(capture), None),
        None => (AudioSetup::Off(AudioOff::Disabled), None),
    };

    let wanted = Arc::new(AtomicBool::new(true));
    let (swap_tx, swap) = mpsc::channel();
    let source = Tee {
        inner: Box::new(capture),
        generation,
        notify,
        wanted: Arc::clone(&wanted),
        last: None,
        swap,
        output: output_for(plan.preset),
        rate: plan.frame_rate,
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
        audio_echoes,
        wanted,
        switcher: Switcher {
            epoch,
            swap: swap_tx,
            audio: audio_swap,
        },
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
    /// The encoder had room again: the quality went back up.
    Raised {
        from: (Preset, FrameRate),
        to: (Preset, FrameRate),
    },
    /// No encoder opens for this size: nothing is sent.
    NoEncoder(Resolution),
    /// The user changed what is shared; the name of a monitor or window
    /// (Windows) is for the screen only.
    Switched(CaptureSource, Option<String>),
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
    /// The quality before the encoder lowered it, to go back to; `None`
    /// once it is back.
    pub lowered_from: Option<(Preset, FrameRate)>,
    pub stream: Option<StreamConfig>,
    /// No encoder opens for the current size.
    pub no_encoder: Option<Resolution>,
    /// Oldest first.
    pub activity: VecDeque<Activity>,
    started_at: Instant,
    names: HashMap<ViewerId, String>,
    /// Sounds for the viewers that came and went, not yet played.
    pub cues: Vec<Cue>,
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
            cues: Vec::new(),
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
                self.cues.push(Cue::Joined);
            }
            HostEvent::ViewerLeft { viewer, reason } => {
                let name = self.name_of(viewer);
                self.names.remove(&viewer);
                self.note(now, Happened::Left(name, reason));
                self.cues.push(Cue::Left);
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
            HostEvent::ProfileRaised { from, to, .. } => {
                if self.lowered_from == Some(to) {
                    self.lowered_from = None;
                }
                self.profile = to;
                self.note(now, Happened::Raised { from, to });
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
    /// The audio sent carries v6cast's own sound: its cues, and what this
    /// computer watches (see [`AudioCapture::includes_own_output`]).
    pub audio_echoes: bool,
    pub feed: Feed,
    /// A preview picture has arrived.
    pub previewing: bool,
    wanted: Arc<AtomicBool>,
    sent: FrameRateMeter,
    bitrate: Bitrate,
    switcher: Option<Switcher>,
    /// Another source is being opened.
    pub switching: Option<Switching>,
}

/// A source opened to replace the shared one, with what it is; `Err(None)`
/// when the user closed the desktop's dialog.
/// A source that opened to take over: its video and what it is, and its
/// audio when that changes with it.
pub struct OpenedSource {
    video: Box<dyn VideoSource>,
    shared: Shared,
    audio: Option<NewAudio>,
}

type Opened = Result<OpenedSource, Option<ShareNotice>>;

/// Another source opening on its own thread, while the old one is sent.
pub struct Switching {
    pub choice: Choice,
    result: Receiver<Opened>,
}

impl Switching {
    /// `audio`: the audio sent now, when it should follow the source.
    fn start(
        choice: Choice,
        mut request: CaptureRequest,
        audio: Option<AudioPlan>,
        notify: Notify,
    ) -> Self {
        let (tx, result) = mpsc::sync_channel(1);
        request.source_id = choice.id;
        let epoch = request.epoch.unwrap_or_else(MediaEpoch::now);
        std::thread::Builder::new()
            .name("v6cast-switch".into())
            .spawn(move || {
                let opened = ScreenCapture::start(request)
                    .map(|capture| {
                        let shared = Shared::of(&capture);
                        let audio = audio.and_then(|current| {
                            let window = window_of(shared.kind, choice.id);
                            let own = window_audio_supported();
                            (!same_audio(shared.kind, window.as_ref(), &current, own)).then(|| {
                                NewAudio::of(AudioCapture::start_auto(
                                    shared.kind,
                                    window.as_ref(),
                                    epoch,
                                ))
                            })
                        });
                        OpenedSource {
                            video: Box::new(capture),
                            shared,
                            audio,
                        }
                    })
                    .map_err(|e| capture_notice(&e));
                // Gone when the user cancelled or stopped: the capture is
                // dropped here.
                let _ = tx.send(opened);
                notify(Wake::Redraw);
            })
            .expect("cannot start a thread");
        Self { choice, result }
    }

    /// The outcome, once there is one. `Err(None)`: the user closed the
    /// desktop's dialog; nothing changes.
    fn poll(&self) -> Option<Opened> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                crate::log_error("changing the source", &"the switch thread stopped");
                Some(Err(Some(ShareNotice::CaptureFailed)))
            }
        }
    }
}

impl Sharing {
    fn new(started: Started, plan: Plan, generation: u64) -> Self {
        let mut sharing = Self::without_host(plan, started.shared, started.audio, generation);
        sharing.audio_echoes = started.audio_echoes;
        sharing.host = Some(started.host);
        sharing.wanted = started.wanted;
        sharing.switcher = Some(started.switcher);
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
            audio_echoes: false,
            previewing: false,
            wanted: Arc::new(AtomicBool::new(false)),
            sent: FrameRateMeter::default(),
            bitrate: Bitrate::default(),
            switcher: None,
            switching: None,
        }
    }

    /// Whether the source can be changed now: not while one is opening.
    pub fn can_switch(&self) -> bool {
        self.switching.is_none()
    }

    /// Opens `choice` to replace what is shared.
    fn switch_to(&mut self, choice: Choice, notify: Notify) {
        let Some(switcher) = &self.switcher else {
            return;
        };
        let mut request = CaptureRequest::new(choice.kind, output_for(self.feed.profile.0));
        request.epoch = Some(switcher.epoch);
        // The audio follows only where it goes through the switch.
        let audio = switcher.audio.as_ref().and(self.audio.clone());
        self.switching = Some(Switching::start(choice, request, audio, notify));
    }

    /// Puts the opened source under the encoder, and says so in the
    /// activity.
    fn take_source(&mut self, choice: Choice, opened: OpenedSource) {
        let OpenedSource {
            video,
            shared,
            audio,
        } = opened;
        if let Some(switcher) = &self.switcher {
            let _ = switcher.swap.send(video);
            if let (Some(audio), Some(swap)) = (audio, &switcher.audio) {
                self.audio = Some(audio.plan.clone());
                self.audio_echoes = audio.echoes;
                let _ = swap.send(audio);
            }
        }
        self.feed.note(
            Instant::now(),
            Happened::Switched(shared.kind, shared.name.clone()),
        );
        self.plan.choice = choice;
        self.shared = shared;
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

/// The addresses viewers can connect to, looked up now and then: they can
/// change while the session runs.
#[derive(Clone, Debug, Default)]
pub struct Address {
    /// The public IPv6 address, found by itself.
    pub addr: Option<Ipv6Addr>,
    /// Every address the invite can carry instead (VPNs, local network).
    pub local: Vec<LocalAddress>,
    checked: Option<Instant>,
}

impl Address {
    /// Looks them up again if they were not looked up in the last few
    /// seconds.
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
        self.local = v6cast_net::discovery::local_addresses();
    }

    /// The address the invite carries: the one picked, while this computer
    /// has it, else the public IPv6 address. `None`: neither.
    pub fn for_invite(&self, picked: Option<Ipv6Addr>) -> Option<Ipv6Addr> {
        picked
            .filter(|ip| self.local.iter().any(|a| a.addr == *ip))
            .or(self.addr)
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
    /// Sounds for what happened, not yet played ([`Share::take_cues`]).
    cues: Vec<Cue>,
    /// The preview on the GPU belongs to a session that is over.
    preview_stale: bool,
    /// A listing of the sources on its way.
    listing: Option<Receiver<Listing>>,
    listed_at: Option<Instant>,
    /// The listed sources' thumbnails (Windows).
    pub thumbs: HashMap<ThumbKey, Thumb>,
    thumbs_made: u64,
    /// A monitor picked while a window is shared, waiting for a yes.
    pub confirm: Option<Choice>,
    /// The preview before the start (Windows).
    pub setup_preview: Option<SetupPreview>,
    /// The last preview's thread, closing its capture.
    preview_closing: Option<Closing>,
    /// The source the preview should show, and since when.
    preview_target: Option<(Choice, Instant)>,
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
            cues: Vec::new(),
            preview_stale: false,
            listing: None,
            listed_at: None,
            thumbs: HashMap::new(),
            thumbs_made: 0,
            confirm: None,
            setup_preview: None,
            preview_closing: None,
            preview_target: None,
        }
    }

    /// Lists the monitors and windows (again), now.
    pub fn load_sources(&mut self) {
        self.take_sources(Sources::load(), Instant::now());
    }

    /// Keeps the list up to date: lists the monitors and windows at once
    /// the first time, then every [`SOURCES_EVERY`] on a thread, except
    /// while a session starts. `true` while it does (Windows): the window
    /// should be drawn again by then.
    pub fn refresh_sources(&mut self, now: Instant) -> bool {
        if self.sources.is_none() {
            self.load_sources();
            // The thumbnails come with the next round: at once.
            self.listed_at = None;
        }
        if let Some(listing) = &self.listing {
            match listing.try_recv() {
                Ok(listing) => {
                    self.listing = None;
                    self.take_sources(listing.sources, now);
                    self.take_thumbs(listing.thumbs, now);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.listing = None,
            }
        }
        if matches!(self.sources, Some(Sources::Dialog)) || self.starting() {
            return false;
        }
        let due = self
            .listed_at
            .is_none_or(|at| now.saturating_duration_since(at) >= SOURCES_EVERY);
        if due && self.listing.is_none() {
            let (tx, rx) = mpsc::sync_channel(1);
            let notify = Arc::clone(&self.notify);
            let made: HashMap<ThumbKey, Instant> =
                self.thumbs.iter().map(|(k, t)| (*k, t.made)).collect();
            let picked = self.choice;
            let spawned = std::thread::Builder::new()
                .name("v6cast-sources".into())
                .spawn(move || {
                    let _ = tx.send(Sources::load_with_thumbs(&made, picked));
                    notify(Wake::Redraw);
                });
            if spawned.is_ok() {
                self.listing = Some(rx);
            }
            self.listed_at = Some(now);
        }
        true
    }

    /// Takes a new listing, in the order of the last one. A picked window
    /// that closed falls back to the primary monitor, and the screen says
    /// so before the start. A shared window that left the list (closed,
    /// hidden, or kept cloaked by its application) ends the sharing: the
    /// capture says so too, but Windows does not always tell it.
    fn take_sources(&mut self, sources: Sources, now: Instant) {
        let sources = sources.in_order_of(self.sources.as_ref());
        let before = self.choice;
        self.choice = before.still_in(&sources);
        if self.choice != before {
            match &self.phase {
                Phase::Setup => self.notice = Some(ShareNotice::SourceGone),
                Phase::Sharing(sharing) if sharing.shared.kind == CaptureSource::Window => {
                    crate::log_error("sharing", &"the shared window left the list of sources");
                    self.stop();
                    self.notice = Some(ShareNotice::CaptureEnded);
                }
                _ => {}
            }
        }
        if let Sources::Listed(list) = &sources {
            self.thumbs
                .retain(|key, _| list.iter().any(|e| key_of(e) == *key));
        } else {
            self.thumbs.clear();
        }
        self.sources = Some(sources);
        self.listed_at = Some(now);
    }

    /// Keeps the new thumbnails of a listing round.
    fn take_thumbs(&mut self, thumbs: Vec<(ThumbKey, Option<Thumbnail>)>, now: Instant) {
        let Some(Sources::Listed(list)) = &self.sources else {
            return;
        };
        for (key, picture) in thumbs {
            if !list.iter().any(|e| key_of(e) == key) {
                continue;
            }
            self.thumbs_made += 1;
            self.thumbs.insert(
                key,
                Thumb {
                    picture: picture.map(Arc::new),
                    version: self.thumbs_made,
                    made: now,
                },
            );
        }
    }

    /// Starts sharing; `plan.choice` is the screen's choice.
    pub fn start(&mut self, plan: Plan) {
        if !matches!(self.phase, Phase::Setup) {
            return;
        }
        self.notice = None;
        self.reveal = false;
        // The session's capture opens once the preview's is closed.
        self.close_setup_preview();
        self.preview_target = None;
        let after = self.preview_closing.take();
        let generation = self.next_generation;
        self.next_generation += 1;
        self.phase = Phase::Starting(Starting::start(
            plan,
            generation,
            Arc::clone(&self.notify),
            after,
        ));
    }

    /// Keeps the preview before the start in step with the screen
    /// (`on_view`: the share screen shows and the window is not
    /// minimized). Returns when to look again, while a pick settles or a
    /// failed preview waits to be tried again.
    pub fn keep_setup_preview(&mut self, on_view: bool, now: Instant) -> Option<Duration> {
        let picked = match &self.sources {
            Some(Sources::Listed(list)) => list.iter().find(|e| self.choice.is(e)),
            _ => None,
        };
        let setup = matches!(self.phase, Phase::Setup);
        let target = setup_preview::wanted(on_view, setup, picked).then_some(self.choice);
        let mut again = None;
        if let Some(preview) = &self.setup_preview {
            let age = now.saturating_duration_since(preview.opened_at);
            if Some(preview.choice) != target {
                self.close_setup_preview();
            } else if preview.ended() {
                if age >= setup_preview::RETRY {
                    self.close_setup_preview();
                } else {
                    again = Some(setup_preview::RETRY - age);
                }
            }
        }
        let Some(choice) = target else {
            self.preview_target = None;
            return None;
        };
        let since = match self.preview_target {
            Some((c, at)) if c == choice => at,
            _ => {
                self.preview_target = Some((choice, now));
                now
            }
        };
        let running = self.setup_preview.as_ref().map(|p| p.choice);
        match setup_preview::step(running, target, since, now) {
            Step::Keep | Step::Close => again,
            Step::Wait(after) => Some(after),
            Step::Open => {
                let generation = self.next_generation;
                self.next_generation += 1;
                self.setup_preview = Some(SetupPreview::start(
                    choice,
                    generation,
                    Arc::clone(&self.notify),
                    self.preview_closing.take(),
                ));
                None
            }
        }
    }

    /// Stops the preview before the start; its picture goes.
    fn close_setup_preview(&mut self) {
        if let Some(preview) = self.setup_preview.take() {
            if preview.showing {
                self.preview_stale = true;
            }
            if let Some(closing) = preview.stop() {
                self.preview_closing = Some(closing);
            }
        }
    }

    /// The preview before the start has a picture on view.
    pub fn setup_previewing(&self) -> bool {
        self.setup_preview
            .as_ref()
            .is_some_and(|p| p.showing && !p.ended())
    }

    /// Changes what is shared to `choice`, when the session allows it.
    pub fn switch(&mut self, choice: Choice) {
        let notify = Arc::clone(&self.notify);
        let Phase::Sharing(sharing) = &mut self.phase else {
            return;
        };
        if !sharing.can_switch() {
            return;
        }
        self.notice = None;
        sharing.switch_to(choice, notify);
    }

    /// A source picked while sharing. From a window to a monitor the
    /// screen asks first: the whole monitor shows more than the window did.
    pub fn pick_while_sharing(&mut self, choice: Choice) {
        let Some(sharing) = self.sharing() else {
            return;
        };
        if !sharing.can_switch() {
            return;
        }
        if sharing.shared.kind == CaptureSource::Window && choice.kind == CaptureSource::Monitor {
            self.confirm = Some(choice);
        } else {
            self.confirm = None;
            self.switch(choice);
        }
    }

    /// The person said yes to sharing the monitor.
    pub fn confirm_switch(&mut self) {
        if let Some(choice) = self.confirm.take() {
            self.switch(choice);
        }
    }

    /// Gives up opening another source: the current one goes on.
    pub fn cancel_switch(&mut self) {
        if let Phase::Sharing(sharing) = &mut self.phase {
            sharing.switching = None;
        }
    }

    /// Back to the setup: cancels a start or stops the session.
    pub fn stop(&mut self) {
        if matches!(self.phase, Phase::Sharing(_)) {
            self.cues.push(Cue::Left);
            self.preview_stale = true;
            // Its invites were sent: the next session gets a new token.
            self.next_token = Secret::generate();
            // A notice about changing the source is over too.
            self.notice = None;
            self.confirm = None;
        }
        // Dropping a Sharing stops its session in the background.
        self.phase = Phase::Setup;
    }

    /// The sounds for what happened since the last call, oldest first.
    pub fn take_cues(&mut self) -> Vec<Cue> {
        std::mem::take(&mut self.cues)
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
                    self.cues.push(Cue::Started);
                    self.preview_stale = true;
                    self.phase = Phase::Sharing(Box::new(sharing));
                }
                Some(Err(notice)) => {
                    self.notice = notice;
                    self.phase = Phase::Setup;
                }
            },
            Phase::Sharing(sharing) => {
                let ended = sharing.poll();
                self.cues.append(&mut sharing.feed.cues);
                if let Some(error) = ended {
                    if let Some(error) = error {
                        crate::log_error("the capture ended", &error);
                    }
                    self.stop();
                    self.notice = Some(ShareNotice::CaptureEnded);
                    return;
                }
                let opened = sharing.switching.as_ref().and_then(Switching::poll);
                if let Some(opened) = opened {
                    let choice = sharing.switching.take().map(|s| s.choice);
                    match (opened, choice) {
                        (Ok(opened), Some(choice)) => {
                            sharing.take_source(choice, opened);
                            self.choice = choice;
                        }
                        (Err(notice), _) => self.notice = notice,
                        (Ok(_), None) => {}
                    }
                }
            }
        }
    }

    /// Takes a preview picture: `true` when it is of the session on and
    /// should be drawn.
    pub fn on_preview(&mut self, generation: u64) -> bool {
        match &mut self.phase {
            Phase::Sharing(s) => s.on_preview(generation),
            Phase::Setup => match &mut self.setup_preview {
                Some(preview) if preview.generation == generation => {
                    preview.showing = true;
                    true
                }
                _ => false,
            },
            Phase::Starting(_) => false,
        }
    }

    /// Whether the preview on the GPU must be forgotten (once).
    pub fn take_preview_reset(&mut self) -> bool {
        std::mem::take(&mut self.preview_stale)
    }

    pub fn starting(&self) -> bool {
        matches!(self.phase, Phase::Starting(_))
    }

    /// Whether this computer shares audio that carries v6cast's own sound,
    /// so a stream watched here would go back out in it.
    pub fn echoes(&self) -> bool {
        self.sharing().is_some_and(|s| s.audio_echoes)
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
    use v6cast_media::audio::SilentReason;
    use v6cast_media::YuvFrame;
    use v6cast_runtime::ScriptedAudio;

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
            model: None,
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

    /// What a source was told, and whether it was dropped.
    #[derive(Default)]
    struct Told {
        output: Option<OutputSize>,
        rate: Option<FrameRate>,
        dropped: bool,
    }

    /// A source of frames of one size that records what it is told.
    struct Sized {
        size: Resolution,
        told: Arc<Mutex<Told>>,
    }

    impl Sized {
        fn new(width: u32, height: u32) -> (Self, Arc<Mutex<Told>>) {
            let told = Arc::new(Mutex::new(Told::default()));
            let source = Self {
                size: Resolution::new(width, height),
                told: Arc::clone(&told),
            };
            (source, told)
        }
    }

    impl VideoSource for Sized {
        fn poll(&mut self) -> Result<Option<CapturedFrame>, CaptureError> {
            Ok(Some(CapturedFrame {
                frame: YuvFrame::black(self.size).unwrap(),
                source_size: self.size,
                timestamp_us: 0,
            }))
        }

        fn set_output(&mut self, output: OutputSize) {
            self.told.lock().unwrap().output = Some(output);
        }

        fn set_frame_rate(&mut self, rate: FrameRate) {
            self.told.lock().unwrap().rate = Some(rate);
        }
    }

    impl Drop for Sized {
        fn drop(&mut self) {
            self.told.lock().unwrap().dropped = true;
        }
    }

    fn tee(inner: Box<dyn VideoSource>) -> (Tee, Sender<Box<dyn VideoSource>>) {
        let (swap_tx, swap) = mpsc::channel();
        let tee = Tee {
            inner,
            generation: 1,
            notify: quiet(),
            wanted: Arc::new(AtomicBool::new(false)),
            last: None,
            swap,
            output: output_for(Preset::P1080),
            rate: FrameRate::Fps60,
        };
        (tee, swap_tx)
    }

    #[test]
    fn a_new_source_takes_over_at_the_size_and_rate_the_encoder_asked_for() {
        let (old, old_told) = Sized::new(1920, 1080);
        let (mut tee, swap) = tee(Box::new(old));
        let first = tee.poll().unwrap().unwrap();
        assert_eq!(first.source_size, Resolution::new(1920, 1080));
        // The encoder lowered the quality since the start.
        tee.set_output(output_for(Preset::P720));
        tee.set_frame_rate(FrameRate::Fps30);

        let (new, new_told) = Sized::new(1280, 1024);
        swap.send(Box::new(new)).unwrap();
        let next = tee.poll().unwrap().unwrap();
        assert_eq!(next.source_size, Resolution::new(1280, 1024), "the new one");
        let told = new_told.lock().unwrap();
        assert_eq!(told.output, Some(output_for(Preset::P720)));
        assert_eq!(told.rate, Some(FrameRate::Fps30));
        drop(told);
        // The old capture is closed on a thread of its own.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !old_told.lock().unwrap().dropped {
            assert!(Instant::now() < deadline, "the old source was not dropped");
            std::thread::yield_now();
        }
    }

    #[test]
    fn the_listing_keeps_the_order_the_windows_appeared_in() {
        let window = |id| entry(id, CaptureSource::Window, false);
        let monitor = entry(1, CaptureSource::Monitor, true);
        let before = Sources::Listed(vec![monitor.clone(), window(10), window(11), window(12)]);
        // The system lists the front window first: 12 was clicked, 11
        // closed and 13 opened.
        let now = Sources::Listed(vec![window(13), window(12), window(10), monitor.clone()]);
        let ids = |s: &Sources| match s {
            Sources::Listed(list) => list.iter().map(|e| e.id.0).collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        assert_eq!(
            ids(&now.clone().in_order_of(Some(&before))),
            vec![1, 10, 12, 13]
        );
        assert_eq!(ids(&now.clone().in_order_of(None)), vec![13, 12, 10, 1]);
        assert_eq!(Sources::Dialog.in_order_of(Some(&before)), Sources::Dialog);
    }

    fn listed_share() -> Share {
        let mut share = Share::new(quiet());
        let mut minimized = entry(3, CaptureSource::Window, false);
        minimized.minimized = true;
        share.take_sources(
            Sources::Listed(vec![
                entry(1, CaptureSource::Monitor, true),
                entry(2, CaptureSource::Window, false),
                minimized,
            ]),
            Instant::now(),
        );
        share
    }

    #[test]
    fn the_preview_waits_for_the_pick_to_settle() {
        let mut share = listed_share();
        let now = Instant::now();
        assert_eq!(
            share.keep_setup_preview(true, now),
            Some(setup_preview::SETTLE)
        );
        assert!(share.setup_preview.is_none(), "not yet");
        assert_eq!(share.keep_setup_preview(false, now), None, "another screen");
        assert!(share.setup_preview.is_none());
        share.choice = Choice {
            kind: CaptureSource::Window,
            id: Some(SourceId(3)),
        };
        assert_eq!(share.keep_setup_preview(true, now), None, "minimized");
        assert!(share.setup_preview.is_none());
    }

    #[test]
    fn the_preview_shows_its_own_pictures_and_follows_the_pick() {
        let mut share = listed_share();
        let now = Instant::now();
        let monitor = share.choice;
        share.setup_preview = Some(SetupPreview::idle(monitor, 5, false, now));
        assert!(!share.on_preview(4), "an older preview's picture");
        assert!(share.on_preview(5));
        assert!(share.setup_previewing());
        assert_eq!(share.keep_setup_preview(true, now), None, "kept");
        assert!(share.setup_preview.is_some());
        share.choice = Choice {
            kind: CaptureSource::Window,
            id: Some(SourceId(2)),
        };
        assert_eq!(
            share.keep_setup_preview(true, now),
            Some(setup_preview::SETTLE)
        );
        assert!(share.setup_preview.is_none(), "the old one closes at once");
        assert!(share.take_preview_reset(), "and its picture goes");
    }

    #[test]
    fn a_preview_that_ended_is_tried_again_later() {
        let mut share = listed_share();
        let now = Instant::now();
        let monitor = share.choice;
        share.setup_preview = Some(SetupPreview::idle(monitor, 5, true, now));
        assert!(!share.setup_previewing());
        assert_eq!(
            share.keep_setup_preview(true, now + Duration::from_millis(500)),
            Some(setup_preview::RETRY - Duration::from_millis(500))
        );
        assert!(share.setup_preview.is_some(), "waits before the retry");
        assert_eq!(share.keep_setup_preview(false, now), None);
        assert!(share.setup_preview.is_none(), "off screen: closed");
    }

    #[test]
    fn thumbnails_go_by_need_then_by_age() {
        let now = Instant::now();
        let window = |id| entry(id, CaptureSource::Window, false);
        let list = vec![
            entry(1, CaptureSource::Monitor, true),
            entry(2, CaptureSource::Monitor, false),
            window(10),
            window(11),
            window(12),
            window(13),
            window(14),
        ];
        let made: HashMap<ThumbKey, Instant> = [
            (CaptureSource::Monitor, 1, Duration::ZERO),
            (CaptureSource::Monitor, 2, Duration::ZERO),
            (CaptureSource::Window, 10, Duration::from_secs(1)),
            (CaptureSource::Window, 11, Duration::from_secs(7)),
            (CaptureSource::Window, 12, Duration::from_secs(20)),
            (CaptureSource::Window, 14, Duration::from_secs(1)),
        ]
        .into_iter()
        .map(|(kind, id, age)| ((kind, SourceId(id)), now - age))
        .collect();
        let picked = Choice {
            kind: CaptureSource::Window,
            id: Some(SourceId(14)),
        };
        let ids: Vec<u64> = thumbs_due(&list, &made, picked, now)
            .iter()
            .map(|e| e.id.0)
            .collect();
        // The picked window, the monitors, the one without a picture, then
        // the stale ones oldest first; 10 is fresh.
        assert_eq!(ids, vec![14, 1, 2, 13, 12, 11]);
    }

    #[test]
    fn thumbnails_follow_the_list() {
        let mut share = Share::new(quiet());
        let now = Instant::now();
        let list = |ids: &[u64]| {
            Sources::Listed(
                ids.iter()
                    .map(|&id| entry(id, CaptureSource::Window, false))
                    .collect(),
            )
        };
        let picture = || {
            Some(Thumbnail {
                size: Resolution::new(1, 1),
                rgba: vec![1, 2, 3, 255],
            })
        };
        let key = |id| (CaptureSource::Window, SourceId(id));
        share.take_sources(list(&[10, 11]), now);
        share.take_thumbs(
            vec![(key(10), picture()), (key(11), None), (key(99), picture())],
            now,
        );
        assert_eq!(share.thumbs.len(), 2, "not for a source that is not listed");
        let first = share.thumbs[&key(10)].version;
        share.take_thumbs(vec![(key(10), picture())], now);
        assert!(
            share.thumbs[&key(10)].version > first,
            "a new picture shows"
        );
        assert!(
            share.thumbs[&key(11)].picture.is_none(),
            "no picture: the drawing"
        );
        share.take_sources(list(&[11]), now);
        assert!(
            !share.thumbs.contains_key(&key(10)),
            "a closed window's goes"
        );
        share.take_sources(Sources::Failed, now);
        assert!(share.thumbs.is_empty());
    }

    #[test]
    fn the_invite_carries_the_picked_address_while_it_is_there() {
        let public: Ipv6Addr = "2001:db8::5".parse().unwrap();
        let radmin = "26.1.2.3"
            .parse::<std::net::Ipv4Addr>()
            .unwrap()
            .to_ipv6_mapped();
        let mut address = Address {
            addr: Some(public),
            local: vec![LocalAddress {
                addr: radmin,
                interface: "Radmin VPN".into(),
                reach: v6cast_net::discovery::Reach::Ipv4,
            }],
            checked: None,
        };
        assert_eq!(address.for_invite(None), Some(public));
        assert_eq!(address.for_invite(Some(radmin)), Some(radmin));
        address.local.clear();
        assert_eq!(
            address.for_invite(Some(radmin)),
            Some(public),
            "the VPN is off"
        );
        address.addr = None;
        assert_eq!(address.for_invite(Some(radmin)), None);
    }

    #[test]
    fn a_picked_window_that_closes_is_said_before_the_start() {
        let mut share = Share::new(quiet());
        let listed = |ids: &[u64]| {
            let mut list = vec![entry(1, CaptureSource::Monitor, true)];
            list.extend(
                ids.iter()
                    .map(|&id| entry(id, CaptureSource::Window, false)),
            );
            Sources::Listed(list)
        };
        let now = Instant::now();
        share.take_sources(listed(&[5, 6]), now);
        share.choice = Choice {
            kind: CaptureSource::Window,
            id: Some(SourceId(6)),
        };
        share.take_sources(listed(&[5, 6, 7]), now);
        assert_eq!(share.choice.id, Some(SourceId(6)));
        assert_eq!(share.notice, None);
        share.take_sources(listed(&[5, 7]), now);
        assert_eq!(share.choice, Choice::default());
        assert_eq!(share.notice, Some(ShareNotice::SourceGone));
    }

    #[test]
    fn a_shared_window_that_leaves_the_list_ends_the_sharing() {
        let listed = |ids: &[u64]| {
            let mut list = vec![entry(1, CaptureSource::Monitor, true)];
            list.extend(
                ids.iter()
                    .map(|&id| entry(id, CaptureSource::Window, false)),
            );
            Sources::Listed(list)
        };
        let window = Choice {
            kind: CaptureSource::Window,
            id: Some(SourceId(6)),
        };
        let now = Instant::now();
        let mut share = Share::new(quiet());
        share.take_sources(listed(&[5, 6]), now);
        share.choice = window;
        let mut live = sharing(AudioChoice::Off);
        live.shared.kind = CaptureSource::Window;
        share.phase = Phase::Sharing(Box::new(live));
        share.take_sources(listed(&[5, 6, 7]), now);
        assert!(share.sharing().is_some(), "still listed");
        share.take_sources(listed(&[5, 7]), now);
        assert!(share.sharing().is_none(), "the window closed");
        assert_eq!(share.notice, Some(ShareNotice::CaptureEnded));

        // A monitor shared under its choice is left to its capture.
        let mut share = Share::new(quiet());
        share.take_sources(listed(&[5]), now);
        share.phase = Phase::Sharing(Box::new(sharing(AudioChoice::Off)));
        share.take_sources(listed(&[]), now);
        assert!(share.sharing().is_some());
    }

    fn sharing(audio: AudioChoice) -> Sharing {
        let plan = Plan {
            choice: Choice::default(),
            preset: Preset::P1080,
            frame_rate: FrameRate::Fps60,
            audio,
            token: Secret::generate(),
            name: "Ana".into(),
            port: 47600,
            encoder: BackendPreference::Auto,
        };
        let shared = Shared {
            kind: CaptureSource::Monitor,
            name: None,
            size: None,
            border: false,
        };
        Sharing::without_host(plan, shared, None, 1)
    }

    /// A source change whose outcome is already there.
    fn switched(choice: Choice, outcome: Opened) -> Switching {
        let (tx, result) = mpsc::sync_channel(1);
        tx.send(outcome).unwrap();
        Switching { choice, result }
    }

    #[test]
    fn the_source_changes_while_sharing() {
        let mut share = Share::new(quiet());
        share.phase = Phase::Sharing(Box::new(sharing(AudioChoice::On)));
        let window = Choice {
            kind: CaptureSource::Window,
            id: Some(SourceId(9)),
        };
        let shared = Shared {
            kind: CaptureSource::Window,
            name: Some("Notes".into()),
            size: Some(Resolution::new(800, 600)),
            border: true,
        };
        let opened = OpenedSource {
            video: Box::new(Frames),
            shared: shared.clone(),
            audio: None,
        };
        share.sharing_mut().unwrap().switching = Some(switched(window, Ok(opened)));
        assert!(!share.sharing().unwrap().can_switch(), "one at a time");
        share.poll();
        let live = share.sharing().unwrap();
        assert!(live.switching.is_none());
        assert_eq!(live.shared, shared);
        assert_eq!(live.plan.choice, window);
        assert_eq!(share.choice, window);
        assert_eq!(
            live.feed.activity.back().map(|a| a.what.clone()),
            Some(Happened::Switched(
                CaptureSource::Window,
                Some("Notes".into())
            ))
        );
        assert!(live.can_switch());
    }

    #[test]
    fn a_source_that_does_not_open_leaves_the_old_one() {
        let mut share = Share::new(quiet());
        share.phase = Phase::Sharing(Box::new(sharing(AudioChoice::Off)));
        let monitor = Choice::default();
        // The user closed the desktop's dialog: nothing to say.
        share.sharing_mut().unwrap().switching = Some(switched(monitor, Err(None)));
        share.poll();
        assert!(share.sharing().is_some());
        assert_eq!(share.notice, None);
        share.sharing_mut().unwrap().switching =
            Some(switched(monitor, Err(Some(ShareNotice::SourceGone))));
        share.poll();
        assert!(share.sharing().is_some(), "still sharing the old one");
        assert_eq!(share.notice, Some(ShareNotice::SourceGone));
        assert!(share.sharing().unwrap().feed.activity.is_empty());
        share.stop();
        assert_eq!(share.notice, None, "over with the session");
    }

    #[test]
    fn a_monitor_after_a_window_is_asked_first() {
        let mut share = Share::new(quiet());
        let mut live = sharing(AudioChoice::On);
        live.shared.kind = CaptureSource::Window;
        share.phase = Phase::Sharing(Box::new(live));
        let monitor = Choice {
            kind: CaptureSource::Monitor,
            id: Some(SourceId(1)),
        };
        share.pick_while_sharing(monitor);
        assert_eq!(share.confirm, Some(monitor), "asked, not switched yet");
        share.confirm = None;
        assert_eq!(share.confirm, None, "a no leaves the window");
        share.pick_while_sharing(monitor);
        share.confirm_switch();
        assert_eq!(share.confirm, None, "a yes switches");
        share.pick_while_sharing(monitor);
        share.stop();
        assert_eq!(
            share.confirm, None,
            "the end of the session drops the question"
        );
    }

    #[test]
    fn other_changes_are_not_asked() {
        let mut share = Share::new(quiet());
        share.phase = Phase::Sharing(Box::new(sharing(AudioChoice::On)));
        for kind in [CaptureSource::Monitor, CaptureSource::Window] {
            share.pick_while_sharing(Choice {
                kind,
                id: Some(SourceId(2)),
            });
            assert_eq!(share.confirm, None, "from a monitor to {kind:?}");
        }
        let mut live = sharing(AudioChoice::On);
        live.shared.kind = CaptureSource::Window;
        share.phase = Phase::Sharing(Box::new(live));
        share.pick_while_sharing(Choice {
            kind: CaptureSource::Window,
            id: Some(SourceId(3)),
        });
        assert_eq!(share.confirm, None, "from a window to another");
    }

    fn chunk(at: u64) -> AudioChunk {
        AudioChunk {
            source: 0,
            samples: vec![0.25; 4],
            timestamp_us: at,
        }
    }

    fn new_audio(chunks: Vec<AudioChunk>, plan: AudioPlan) -> NewAudio {
        NewAudio {
            silent: matches!(plan, AudioPlan::Silent(_)),
            input: Box::new(ScriptedAudio::new(chunks)),
            plan,
            echoes: false,
        }
    }

    #[test]
    fn the_audio_follows_the_source() {
        let mut share = Share::new(quiet());
        let mut live = sharing(AudioChoice::On);
        live.audio = Some(AudioPlan::SystemLoopback);
        live.audio_echoes = true;
        let (video_swap, _video) = mpsc::channel();
        let (audio_swap, audio) = mpsc::channel();
        live.switcher = Some(Switcher {
            epoch: MediaEpoch::now(),
            swap: video_swap,
            audio: Some(audio_swap),
        });
        share.phase = Phase::Sharing(Box::new(live));
        assert!(share.echoes(), "the system's audio with v6cast's own");
        let window = Choice {
            kind: CaptureSource::Window,
            id: Some(SourceId(9)),
        };
        let opened = OpenedSource {
            video: Box::new(Frames),
            shared: Shared {
                kind: CaptureSource::Window,
                name: None,
                size: None,
                border: false,
            },
            audio: Some(new_audio(Vec::new(), AudioPlan::Process { process_id: 42 })),
        };
        share.sharing_mut().unwrap().switching = Some(switched(window, Ok(opened)));
        share.poll();
        let live = share.sharing().unwrap();
        assert_eq!(live.audio, Some(AudioPlan::Process { process_id: 42 }));
        assert!(!share.echoes(), "a window's own audio has none of v6cast's");
        assert!(
            audio.try_recv().is_ok(),
            "the new audio goes to the session"
        );
    }

    #[test]
    fn the_session_s_audio_takes_the_new_capture() {
        let (swap_tx, swap) = mpsc::channel();
        let mut input = AudioSwitch {
            inner: Box::new(ScriptedAudio::new([chunk(10_000)])),
            silent: false,
            swap,
        };
        let wait = Duration::from_millis(1);
        assert_eq!(input.recv_timeout(wait).unwrap().timestamp_us, 10_000);
        swap_tx
            .send(new_audio(vec![chunk(20_000)], AudioPlan::SystemLoopback))
            .unwrap();
        assert_eq!(input.recv_timeout(wait).unwrap().timestamp_us, 20_000);
        swap_tx
            .send(new_audio(
                vec![chunk(30_000)],
                AudioPlan::Silent(SilentReason::NoSink),
            ))
            .unwrap();
        assert!(input.recv_timeout(wait).is_none(), "a silent capture waits");
    }

    #[test]
    fn the_audio_is_kept_when_it_would_be_the_same() {
        let window = |pid| WindowIdentity {
            process_id: Some(pid),
            app_id: None,
        };
        let system = AudioPlan::SystemLoopback;
        let app = AudioPlan::Process { process_id: 7 };
        let (monitor, win) = (CaptureSource::Monitor, CaptureSource::Window);
        assert!(same_audio(monitor, None, &system, true));
        assert!(
            !same_audio(monitor, None, &app, true),
            "a window to a monitor"
        );
        assert!(
            same_audio(win, Some(&window(7)), &app, true),
            "same application"
        );
        assert!(
            !same_audio(win, Some(&window(8)), &app, true),
            "another one"
        );
        assert!(
            !same_audio(win, Some(&window(8)), &system, true),
            "a monitor to a window"
        );
        assert!(
            same_audio(win, Some(&window(8)), &system, false),
            "no window audio here"
        );
        assert!(same_audio(win, None, &system, true), "an unknown owner");
        let silent = AudioPlan::Silent(SilentReason::NoSink);
        assert!(!same_audio(monitor, None, &silent, true), "tried again");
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
        let (mut tee, _swap) = tee(Box::new(Frames));
        tee.generation = 7;
        tee.notify = notify;
        tee.wanted = Arc::clone(&wanted);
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
    fn viewers_coming_and_going_and_the_end_are_cued() {
        let mut share = Share::new(quiet());
        share.stop();
        assert!(share.take_cues().is_empty(), "nothing ended");
        share.phase = Phase::Sharing(Box::new(sharing(AudioChoice::Off)));
        if let Phase::Sharing(sharing) = &mut share.phase {
            let now = Instant::now();
            sharing.feed.apply(now, joined(1, "Ana"));
            let left = HostEvent::ViewerLeft {
                viewer: ViewerId(1),
                reason: LeaveReason::Disconnected,
            };
            sharing.feed.apply(now, left);
        }
        share.poll();
        assert_eq!(share.take_cues(), [Cue::Joined, Cue::Left]);
        share.stop();
        assert_eq!(share.take_cues(), [Cue::Left]);
        assert!(share.take_cues().is_empty(), "taken once");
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
    fn the_note_goes_once_the_quality_is_back_where_it_was() {
        let start = Instant::now();
        let p1440_60 = (Preset::P1440, FrameRate::Fps60);
        let p1440_30 = (Preset::P1440, FrameRate::Fps30);
        let p1080_30 = (Preset::P1080, FrameRate::Fps30);
        let mut feed = Feed::new(p1440_60, start);
        let lowered = |from, to| HostEvent::ProfileLowered {
            from,
            to,
            encode_time: Duration::from_millis(20),
            frame_period: Duration::from_micros(16_667),
        };
        let raised = |from, to| HostEvent::ProfileRaised {
            from,
            to,
            encode_time: Duration::from_millis(8),
            predicted: Duration::from_millis(8),
            frame_period: Duration::from_micros(16_667),
        };
        feed.apply(start, lowered(p1440_60, p1440_30));
        feed.apply(start, lowered(p1440_30, p1080_30));
        // A step back up, not all the way: the note stays.
        assert_eq!(feed.apply(start, raised(p1080_30, p1440_30)), None);
        assert_eq!(feed.profile, p1440_30);
        assert_eq!(feed.lowered_from, Some(p1440_60));
        feed.apply(start, raised(p1440_30, p1440_60));
        assert_eq!(feed.profile, p1440_60);
        assert_eq!(feed.lowered_from, None);
        let lines: Vec<&Happened> = feed.activity.iter().map(|a| &a.what).collect();
        assert_eq!(
            lines.last(),
            Some(&&Happened::Raised {
                from: p1440_30,
                to: p1440_60
            })
        );
        assert_eq!(lines.len(), 4);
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
            encoder: BackendPreference::Auto,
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
