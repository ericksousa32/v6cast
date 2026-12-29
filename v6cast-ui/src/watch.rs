//! Watching a host, without the drawing: what the form holds, the connection
//! on its own thread, the session and what is measured of it.
//!
//! Connecting blocks for up to ten seconds, and stopping for up to three, so
//! both run on threads of their own; the window never waits on the network.
//! Pictures reach the window through [`Wake`] events, each tagged with its
//! session's number so a picture of a session already left is dropped.

use std::collections::VecDeque;
use std::fmt;
use std::net::{Ipv6Addr, SocketAddrV6};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use v6cast_media::codec::{open_decoder, BackendPreference};
use v6cast_media::{Backend, Resolution, YuvFrame};
use v6cast_net::{GroupToken, NetError};
use v6cast_protocol::control::MAX_PEER_NAME_LEN;
use v6cast_protocol::{AudioConfig, StreamConfig};
use v6cast_runtime::viewer_session::VIEWER_STOP_TIMEOUT;
use v6cast_runtime::{
    DeviceOutput, EndReason, Picture, RuntimeError, ViewerConfig, ViewerEvent, ViewerSession,
    ViewerSettings,
};

use crate::invite::{parse_address, Invite, InviteError};
use crate::sounds::Cue;
use crate::token::{Secret, TokenError};

/// What the threads of a session send the window.
pub enum Wake {
    /// A new picture of session number `.0`.
    Picture(u64, Picture),
    /// A copy of what shared session number `.0` sends, for its preview.
    Preview(u64, YuvFrame),
    /// Something changed: draw again.
    Redraw,
}

/// Sends a [`Wake`] to the window.
pub type Notify = Arc<dyn Fn(Wake) + Send + Sync>;

/// Something to tell the user on the form: why the typed text cannot be
/// used, why the connection failed, or why the session ended. Translated
/// when drawn, so it follows a change of language.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    Invite(InviteError),
    /// The address typed by hand.
    Address(InviteError),
    /// The token typed by hand.
    Token(TokenError),
    NameEmpty,
    NameTooLong,
    Rejected,
    /// Nothing answered.
    NoAnswer,
    /// This computer has no route to the host's address.
    NoRoute,
    /// The host could not be reached (the network's error is logged).
    Unreachable,
    NoDecoder,
    /// The host runs another version of v6cast.
    Version,
    /// The computer at the address did not prove that it knows the token.
    Impostor,
    Failed,
    Ended(EndReason),
}

impl Notice {
    /// An error, as opposed to news (a session that ended normally).
    pub fn is_error(&self) -> bool {
        !matches!(self, Notice::Ended(EndReason::HostClosed))
    }
}

/// What the form holds. It keeps its text while the user watches, so
/// connecting again needs no retyping.
#[derive(Clone, Debug, Default)]
pub struct Form {
    pub invite: String,
    /// The address and token typed apart, not as one invite.
    pub manual: bool,
    pub address: String,
    pub token: String,
    pub name: String,
    /// Keep the invite in the Recent list once connected.
    pub remember: bool,
    pub notice: Option<Notice>,
}

/// Where to connect, and as whom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub addr: SocketAddrV6,
    pub token: Secret,
    pub name: String,
}

impl Form {
    /// The host, token and name the form holds, or what is wrong with them.
    pub fn target(&self) -> Result<Target, Notice> {
        let (addr, token) = if self.manual {
            let addr = parse_address(&self.address).map_err(Notice::Address)?;
            let token = Secret::new(self.token.trim()).map_err(Notice::Token)?;
            (addr, token)
        } else {
            let invite = Invite::parse(&self.invite).map_err(Notice::Invite)?;
            (invite.addr, invite.token)
        };
        Ok(Target {
            addr,
            token,
            name: self.viewer_name()?,
        })
    }

    /// The name to watch as, or what is wrong with it.
    pub fn viewer_name(&self) -> Result<String, Notice> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err(Notice::NameEmpty);
        }
        if name.len() > MAX_PEER_NAME_LEN {
            return Err(Notice::NameTooLong);
        }
        Ok(name.to_owned())
    }
}

/// How loud the host's audio plays at the start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Loudness {
    pub muted: bool,
    /// From 0 to 100, as the slider shows it.
    pub volume: u8,
}

/// The gain for a slider position from 0 to 100: squared, so the slider's
/// middle sounds about half as loud rather than barely quieter.
pub fn gain(volume: u8) -> f32 {
    let v = f32::from(volume.min(100)) / 100.0;
    v * v
}

/// A connection being made on its own thread.
pub struct Connecting {
    pub addr: SocketAddrV6,
    pub generation: u64,
    /// The host's name, when it came from the Recent list: shown in place
    /// of the address.
    pub label: Option<String>,
    /// Where it connects, for the Recent list.
    invite: Invite,
    /// Add the invite to the Recent list once connected.
    remember: bool,
    result: Receiver<Result<Connected, Notice>>,
}

struct Connected {
    session: ViewerSession,
    local_host: bool,
    /// Muted for an echo (see [`Watching::guard_echo`]): whether it would
    /// have started muted otherwise.
    echo_guard: Option<bool>,
}

impl Connecting {
    /// Starts connecting to `target`. `generation` numbers the session's
    /// pictures; `notify` wakes the window when the connection is made or
    /// fails, and for each picture after that. `echoes`: this computer
    /// shares system audio that carries v6cast's own (the audio then starts
    /// muted, see [`Watching::guard_echo`]). `decoder`: hardware decoding
    /// when it works, or the CPU alone.
    pub fn start(
        target: Target,
        loudness: Loudness,
        echoes: bool,
        decoder: BackendPreference,
        generation: u64,
        notify: Notify,
    ) -> Self {
        let (tx, result) = mpsc::sync_channel(1);
        let addr = target.addr;
        let invite = Invite::new(target.addr, target.token.clone());
        std::thread::Builder::new()
            .name("v6cast-connect".into())
            .spawn(move || {
                let connected = connect(
                    target,
                    loudness,
                    echoes,
                    decoder,
                    generation,
                    Arc::clone(&notify),
                );
                // Gone when the user cancelled: the session is dropped here,
                // which stops it.
                let _ = tx.send(connected);
                notify(Wake::Redraw);
            })
            .expect("cannot start a thread");
        Self {
            addr,
            generation,
            label: None,
            invite,
            remember: false,
            result,
        }
    }

    /// The outcome, once there is one.
    fn poll(&self) -> Option<Result<Connected, Notice>> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                crate::log_error("connecting", &"the connection thread stopped");
                Some(Err(Notice::Failed))
            }
        }
    }
}

fn connect(
    target: Target,
    loudness: Loudness,
    echoes: bool,
    decoder: BackendPreference,
    generation: u64,
    notify: Notify,
) -> Result<Connected, Notice> {
    let token = GroupToken::new(target.token.expose()).map_err(|e| {
        crate::log_error("connecting", &e);
        Notice::Failed
    })?;
    let decoder = open_decoder(decoder).map_err(|e| {
        crate::log_error("opening the video decoder", &e);
        Notice::NoDecoder
    })?;
    // A host on this machine would capture this viewer's sound and send it
    // back, an echo that grows: start muted.
    let local_host = on_this_machine(*target.addr.ip());
    let echo_guard = echoes.then_some(loudness.muted || local_host);
    let settings = ViewerSettings {
        start_muted: loudness.muted || local_host || echoes,
        start_gain: gain(loudness.volume),
        ..ViewerSettings::default()
    };
    let config = ViewerConfig::new(target.addr, token, target.name);
    let session = ViewerSession::connect_with_audio(
        &config,
        settings,
        Box::new(decoder),
        Box::new(DeviceOutput),
    )
    .map_err(|e| notice_for(&e))?;
    forward_pictures(&session, generation, notify);
    Ok(Connected {
        session,
        local_host,
        echo_guard,
    })
}

/// What to tell the user about a failed connection.
fn notice_for(error: &RuntimeError) -> Notice {
    match error {
        RuntimeError::Net(NetError::AuthRejected) => Notice::Rejected,
        RuntimeError::Net(NetError::VersionMismatch) => Notice::Version,
        RuntimeError::Net(e @ NetError::ServerAuthFailed) => {
            crate::log_error("connecting", e);
            Notice::Impostor
        }
        RuntimeError::ConnectTimeout(_) => Notice::NoAnswer,
        RuntimeError::Net(e) if e.is_timeout() => Notice::NoAnswer,
        RuntimeError::Net(e) if e.is_no_route() => Notice::NoRoute,
        RuntimeError::Net(
            e @ (NetError::Io(_) | NetError::Connect(_) | NetError::Connection(_)),
        ) => {
            crate::log_error("connecting", e);
            Notice::Unreachable
        }
        RuntimeError::Config(v6cast_runtime::ConfigError::EmptyPeerName) => Notice::NameEmpty,
        RuntimeError::Config(v6cast_runtime::ConfigError::PeerNameTooLong { .. }) => {
            Notice::NameTooLong
        }
        RuntimeError::Codec(e) => {
            crate::log_error("opening the video decoder", e);
            Notice::NoDecoder
        }
        e => {
            crate::log_error("connecting", e);
            Notice::Failed
        }
    }
}

fn on_this_machine(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return v4.is_loopback() || v6cast_net::discovery::local_ipv4().contains(&v4);
    }
    ip.is_loopback()
        || v6cast_net::discovery::system_snapshot()
            .candidates
            .iter()
            .any(|c| c.addr == ip)
}

/// Sends each new picture to the window; wakes it every quarter second
/// without pictures too, so the statistics and the end of the session show.
fn forward_pictures(session: &ViewerSession, generation: u64, notify: Notify) {
    let pictures = Arc::clone(session.pictures());
    std::thread::Builder::new()
        .name("v6cast-pictures".into())
        .spawn(move || loop {
            match pictures.wait_timeout(Duration::from_millis(250)) {
                Some(picture) => notify(Wake::Picture(generation, picture)),
                None if pictures.is_closed() => {
                    notify(Wake::Redraw);
                    return;
                }
                None => notify(Wake::Redraw),
            }
        })
        .expect("cannot start a thread");
}

/// Stops a session on a thread of its own: it can take a few seconds.
fn stop_in_background(session: ViewerSession) {
    let _ = std::thread::Builder::new()
        .name("v6cast-stop".into())
        .spawn(move || {
            let _ = session.stop_within(VIEWER_STOP_TIMEOUT);
        });
}

/// Pictures shown in the last second.
#[derive(Debug, Default)]
pub struct RateMeter {
    times: VecDeque<Instant>,
}

impl RateMeter {
    pub fn record(&mut self, at: Instant) {
        self.times.push_back(at);
        self.trim(at);
    }

    /// Pictures in the second before `now`.
    pub fn per_second(&mut self, now: Instant) -> usize {
        self.trim(now);
        self.times.len()
    }

    fn trim(&mut self, now: Instant) {
        while let Some(&first) = self.times.front() {
            if now.saturating_duration_since(first) > Duration::from_secs(1) {
                self.times.pop_front();
            } else {
                break;
            }
        }
    }
}

/// The bitrate received, from the byte counter, measured over a second.
#[derive(Debug, Default)]
pub struct Bitrate {
    last: Option<(Instant, u64)>,
    mbits: Option<f64>,
}

impl Bitrate {
    pub fn update(&mut self, now: Instant, bytes: u64) -> Option<f64> {
        match self.last {
            None => self.last = Some((now, bytes)),
            Some((at, before)) => {
                let elapsed = now.saturating_duration_since(at).as_secs_f64();
                if elapsed >= 1.0 {
                    let bits = bytes.saturating_sub(before) as f64 * 8.0;
                    self.mbits = Some(bits / elapsed / 1e6);
                    self.last = Some((now, bytes));
                }
            }
        }
        self.mbits
    }
}

/// The host's audio, as far as this viewer knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioState {
    /// Not announced yet.
    Waiting,
    /// The host sends none.
    NotSent,
    /// Plays through this output (`PipeWire`, `WASAPI`).
    Playing(String),
    /// Cannot play here.
    Unavailable,
}

/// A session being watched.
pub struct Watching {
    session: Option<ViewerSession>,
    pub addr: SocketAddrV6,
    pub generation: u64,
    /// The host is this computer: the audio started muted.
    pub local_host: bool,
    /// Muted while this computer shares system audio that carries v6cast's
    /// own: whether the audio was muted before.
    echo_guard: Option<bool>,
    pub stream: Option<StreamConfig>,
    /// The size of the last picture, and who decoded it.
    pub picture: Option<(Resolution, Backend)>,
    pub audio: AudioState,
    shown: RateMeter,
    bitrate: Bitrate,
    /// How many watch the host, this viewer included, as last told.
    pub audience: Option<u16>,
    /// Sounds for the other viewers that came and went, not yet played.
    cues: Vec<Cue>,
}

/// Figures for the statistics panel.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Figures {
    pub stream: Option<StreamConfig>,
    pub picture: Option<(Resolution, Backend)>,
    pub shown_fps: usize,
    pub rtt: Duration,
    pub mbits: Option<f64>,
    pub audio: Option<AudioState>,
    pub muted: bool,
}

impl Watching {
    fn new(connected: Connected, addr: SocketAddrV6, generation: u64) -> Self {
        Self {
            session: Some(connected.session),
            addr,
            generation,
            local_host: connected.local_host,
            echo_guard: connected.echo_guard,
            stream: None,
            picture: None,
            audio: AudioState::Waiting,
            shown: RateMeter::default(),
            bitrate: Bitrate::default(),
            audience: None,
            cues: Vec::new(),
        }
    }

    /// The name the host gave itself.
    pub fn host_name(&self) -> &str {
        self.session.as_ref().map_or("", |s| s.host_name())
    }

    /// Takes a picture of this session (`false` for one of an older session).
    pub fn on_picture(&mut self, generation: u64, picture: &Picture) -> bool {
        if generation != self.generation {
            return false;
        }
        self.picture = Some((picture.frame.resolution(), picture.backend));
        self.shown.record(Instant::now());
        true
    }

    /// Reads the session's events; the reason it ended, if it did.
    fn poll(&mut self) -> Option<EndReason> {
        let session = self.session.as_ref()?;
        for event in session.events().try_iter() {
            match event {
                ViewerEvent::StreamStarted(config) => self.stream = Some(config),
                ViewerEvent::AudioAnnounced(config) => {
                    if !sends_audio(&config) {
                        self.audio = AudioState::NotSent;
                    }
                }
                ViewerEvent::AudioStarted(backend) => self.audio = AudioState::Playing(backend),
                ViewerEvent::AudioUnavailable(_) => self.audio = AudioState::Unavailable,
                ViewerEvent::Audience(viewers) => {
                    let before = self.audience.replace(viewers);
                    self.cues.extend(audience_cue(before, viewers));
                }
                ViewerEvent::Ended(reason) => return Some(reason),
            }
        }
        session.ended()
    }

    pub fn muted(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.audio_muted())
    }

    /// Keeps the audio muted while this computer shares system audio that
    /// carries v6cast's own (`echoes`): what this viewer plays would go back
    /// out in that audio, to the host when it watches too, an echo that
    /// grows. When the share ends, the audio is as it was before, unless the
    /// user turned it on meanwhile.
    pub fn guard_echo(&mut self, echoes: bool) {
        let Some(session) = &self.session else {
            return;
        };
        let (guard, set) = echo_step(echoes, self.echo_guard, session.audio_muted());
        self.echo_guard = guard;
        if let Some(muted) = set {
            session.set_audio_muted(muted);
        }
    }

    /// Whether the audio is muted for an echo (see [`Watching::guard_echo`]).
    pub fn echo_guarded(&self) -> bool {
        self.echo_guard.is_some()
    }

    pub fn set_loudness(&self, loudness: Loudness) {
        if let Some(session) = &self.session {
            session.set_audio_muted(loudness.muted);
            session.set_audio_gain(gain(loudness.volume));
        }
    }

    pub fn figures(&mut self) -> Figures {
        let now = Instant::now();
        let stats = self.session.as_ref().map(|s| s.stats()).unwrap_or_default();
        Figures {
            stream: self.stream,
            picture: self.picture,
            shown_fps: self.shown.per_second(now),
            rtt: stats.rtt,
            mbits: self.bitrate.update(now, stats.bytes),
            audio: Some(self.audio.clone()),
            muted: stats.audio_muted,
        }
    }

    /// Stops the session and waits for it (a few seconds at most).
    fn stop_now(&mut self) {
        if let Some(session) = self.session.take() {
            let _ = session.stop_within(VIEWER_STOP_TIMEOUT);
        }
    }

    /// Stops the session (in the background).
    fn leave(&mut self) {
        if let Some(session) = self.session.take() {
            stop_in_background(session);
        }
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        self.leave();
    }
}

/// One step of [`Watching::guard_echo`]: the new guard (whether the audio
/// was muted before the guard muted it), and the mute to set, if any.
fn echo_step(echoes: bool, guard: Option<bool>, muted: bool) -> (Option<bool>, Option<bool>) {
    match (echoes, guard) {
        (true, None) => (Some(muted), (!muted).then_some(true)),
        (false, Some(before)) => (None, (muted && !before).then_some(false)),
        _ => (guard, None),
    }
}

/// The sound for a new count of viewers: none for the first, the one this
/// viewer joined into (its own arrival has a sound already).
fn audience_cue(before: Option<u16>, now: u16) -> Option<Cue> {
    match before {
        Some(before) if now > before => Some(Cue::Joined),
        Some(before) if now < before => Some(Cue::Left),
        _ => None,
    }
}

fn sends_audio(config: &AudioConfig) -> bool {
    matches!(config, AudioConfig::Opus(_))
}

/// How a connection ended, for the Recent list ([`Watch::take_outcomes`]).
pub enum Outcome {
    /// Connected with `invite` to a host that calls itself `host`;
    /// `remember`: the user asked to keep the invite.
    Connected {
        invite: Invite,
        host: String,
        remember: bool,
    },
    /// The host refused the token: its session is over.
    Refused { token: Secret },
}

impl fmt::Debug for Outcome {
    // Neither the host's name, its address nor the token is for the logs.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connected { remember, .. } => f
                .debug_struct("Connected")
                .field("remember", remember)
                .finish_non_exhaustive(),
            Self::Refused { .. } => f.debug_struct("Refused").finish_non_exhaustive(),
        }
    }
}

/// The watch screen's state.
pub enum Phase {
    Form,
    Connecting(Connecting),
    Watching(Box<Watching>),
}

/// The watch screen: its form and what happens after Connect.
pub struct Watch {
    pub form: Form,
    pub phase: Phase,
    next_generation: u64,
    notify: Notify,
    /// The picture on the GPU belongs to a session that is over.
    video_stale: bool,
    /// Sounds for what happened, not yet played ([`Watch::take_cues`]).
    cues: Vec<Cue>,
    /// How connections ended, not yet taken ([`Watch::take_outcomes`]).
    outcomes: Vec<Outcome>,
}

impl Watch {
    pub fn new(name: String, notify: Notify) -> Self {
        Self {
            form: Form {
                name,
                ..Form::default()
            },
            phase: Phase::Form,
            next_generation: 1,
            notify,
            video_stale: false,
            cues: Vec::new(),
            outcomes: Vec::new(),
        }
    }

    /// Connects to what the form holds; on bad input, says why on the form.
    /// `echoes` and `decoder`: see [`Connecting::start`].
    pub fn connect(&mut self, loudness: Loudness, echoes: bool, decoder: BackendPreference) {
        if !matches!(self.phase, Phase::Form) {
            return;
        }
        match self.form.target() {
            Ok(target) => {
                let remember = self.form.remember;
                self.start(target, None, remember, loudness, echoes, decoder);
            }
            Err(notice) => self.form.notice = Some(notice),
        }
    }

    /// Connects to an invite of the Recent list, to a host shown as
    /// `label`, under the form's name. A session being watched or a
    /// connection being made ends first.
    pub fn connect_saved(
        &mut self,
        invite: Invite,
        label: String,
        loudness: Loudness,
        echoes: bool,
        decoder: BackendPreference,
    ) {
        self.leave();
        match self.form.viewer_name() {
            Ok(name) => {
                let target = Target {
                    addr: invite.addr,
                    token: invite.token,
                    name,
                };
                self.start(target, Some(label), false, loudness, echoes, decoder);
            }
            Err(notice) => self.form.notice = Some(notice),
        }
    }

    fn start(
        &mut self,
        target: Target,
        label: Option<String>,
        remember: bool,
        loudness: Loudness,
        echoes: bool,
        decoder: BackendPreference,
    ) {
        self.form.notice = None;
        let generation = self.next_generation;
        self.next_generation += 1;
        let mut connecting = Connecting::start(
            target,
            loudness,
            echoes,
            decoder,
            generation,
            Arc::clone(&self.notify),
        );
        connecting.label = label;
        connecting.remember = remember;
        self.phase = Phase::Connecting(connecting);
    }

    /// Back to the form: cancels a connection or leaves a session.
    pub fn leave(&mut self) {
        if matches!(self.phase, Phase::Watching(_)) {
            self.video_stale = true;
            self.cues.push(Cue::Left);
        }
        // Dropping a Watching stops its session in the background.
        self.phase = Phase::Form;
    }

    /// Whether a connection is being made.
    pub fn connecting(&self) -> bool {
        matches!(self.phase, Phase::Connecting(_))
    }

    /// The sounds for what happened since the last call, oldest first.
    pub fn take_cues(&mut self) -> Vec<Cue> {
        std::mem::take(&mut self.cues)
    }

    /// How connections ended since the last call, oldest first.
    pub fn take_outcomes(&mut self) -> Vec<Outcome> {
        std::mem::take(&mut self.outcomes)
    }

    /// Ends the session as the application closes: waits for it to stop,
    /// so the host sees this viewer leave rather than time out.
    pub fn shutdown(&mut self) {
        if let Phase::Watching(watching) = &mut self.phase {
            watching.stop_now();
        }
        self.phase = Phase::Form;
    }

    /// Moves on when the connection is made or fails, or the session ends.
    pub fn poll(&mut self) {
        match &mut self.phase {
            Phase::Form => {}
            Phase::Connecting(connecting) => match connecting.poll() {
                None => {}
                Some(Ok(connected)) => {
                    let watching = Watching::new(connected, connecting.addr, connecting.generation);
                    if connecting.remember {
                        // The tick counts for the connection it was given to.
                        self.form.remember = false;
                    }
                    self.outcomes.push(Outcome::Connected {
                        invite: connecting.invite.clone(),
                        host: watching.host_name().to_owned(),
                        remember: connecting.remember,
                    });
                    self.cues.push(Cue::Joined);
                    self.video_stale = true;
                    self.phase = Phase::Watching(Box::new(watching));
                }
                Some(Err(notice)) => {
                    if notice == Notice::Rejected {
                        self.outcomes.push(Outcome::Refused {
                            token: connecting.invite.token.clone(),
                        });
                    }
                    self.form.notice = Some(notice);
                    self.phase = Phase::Form;
                }
            },
            Phase::Watching(watching) => {
                let ended = watching.poll();
                self.cues.append(&mut watching.cues);
                if let Some(reason) = ended {
                    self.form.notice =
                        (reason != EndReason::Stopped).then_some(Notice::Ended(reason));
                    self.leave();
                }
            }
        }
    }

    /// Takes a picture for the screen: `true` when it is for the session
    /// being watched and should be drawn.
    pub fn on_picture(&mut self, generation: u64, picture: &Picture) -> bool {
        match &mut self.phase {
            Phase::Watching(w) => w.on_picture(generation, picture),
            _ => false,
        }
    }

    /// Whether the picture on the GPU must be forgotten (once).
    pub fn take_video_reset(&mut self) -> bool {
        std::mem::take(&mut self.video_stale)
    }

    pub fn watching(&self) -> Option<&Watching> {
        match &self.phase {
            Phase::Watching(w) => Some(w),
            _ => None,
        }
    }

    pub fn watching_mut(&mut self) -> Option<&mut Watching> {
        match &mut self.phase {
            Phase::Watching(w) => Some(w),
            _ => None,
        }
    }
}

/// When the controls over the picture hide: some seconds after the pointer
/// last moved, unless it rests on them.
#[derive(Clone, Copy, Debug)]
pub struct Controls {
    last_activity: Instant,
}

/// How long the controls stay after the pointer stops.
pub const CONTROLS_HIDE_AFTER: Duration = Duration::from_secs(3);

impl Controls {
    pub fn new(now: Instant) -> Self {
        Self { last_activity: now }
    }

    /// The pointer moved, a key was pressed, or a control was used.
    pub fn poke(&mut self, now: Instant) {
        self.last_activity = now;
    }

    /// Whether they show at `now`; `held` when the pointer is on them.
    pub fn visible(&self, now: Instant, held: bool) -> bool {
        held || now.saturating_duration_since(self.last_activity) < CONTROLS_HIDE_AFTER
    }

    /// How long until they hide, if they show.
    pub fn hide_in(&self, now: Instant) -> Option<Duration> {
        CONTROLS_HIDE_AFTER.checked_sub(now.saturating_duration_since(self.last_activity))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INVITE: &str = "v6cast://[2001:db8::1]:47600#Abcd-2345-Efgh-6789-Jkmn";

    fn form() -> Form {
        Form {
            invite: INVITE.into(),
            name: "Ana".into(),
            ..Form::default()
        }
    }

    #[test]
    fn the_form_reads_an_invite() {
        let target = form().target().unwrap();
        assert_eq!(target.addr, "[2001:db8::1]:47600".parse().unwrap());
        assert_eq!(target.token.expose(), "Abcd-2345-Efgh-6789-Jkmn");
        assert_eq!(target.name, "Ana");
    }

    #[test]
    fn the_form_reads_an_address_and_token_typed_apart() {
        let form = Form {
            manual: true,
            address: "2001:db8::7".into(),
            token: "  a long shared secret ".into(),
            ..form()
        };
        let target = form.target().unwrap();
        assert_eq!(target.addr, "[2001:db8::7]:47600".parse().unwrap());
        assert_eq!(target.token.expose(), "a long shared secret");
    }

    #[test]
    fn the_form_says_what_is_wrong() {
        let cases = [
            (
                Form {
                    invite: "hello".into(),
                    ..form()
                },
                Notice::Invite(InviteError::NotAnInvite),
            ),
            (
                Form {
                    manual: true,
                    address: "example.com".into(),
                    token: "a long shared secret".into(),
                    ..form()
                },
                Notice::Address(InviteError::BadAddress),
            ),
            (
                Form {
                    manual: true,
                    address: "2001:db8::1".into(),
                    token: "short".into(),
                    ..form()
                },
                Notice::Token(TokenError::TooShort),
            ),
            (
                Form {
                    name: "  ".into(),
                    ..form()
                },
                Notice::NameEmpty,
            ),
            (
                Form {
                    name: "n".repeat(65),
                    ..form()
                },
                Notice::NameTooLong,
            ),
        ];
        for (form, notice) in cases {
            assert_eq!(form.target(), Err(notice));
        }
    }

    #[test]
    fn network_errors_read_as_what_to_do() {
        assert_eq!(
            notice_for(&RuntimeError::Net(NetError::AuthRejected)),
            Notice::Rejected
        );
        assert_eq!(
            notice_for(&RuntimeError::ConnectTimeout(Duration::from_secs(10))),
            Notice::NoAnswer
        );
        assert_eq!(
            notice_for(&RuntimeError::Net(NetError::AuthTimeout)),
            Notice::NoAnswer
        );
        assert_eq!(
            notice_for(&RuntimeError::Net(NetError::Io(
                std::io::ErrorKind::TimedOut.into()
            )),),
            Notice::NoAnswer
        );
        assert_eq!(
            notice_for(&RuntimeError::Net(NetError::Io(
                std::io::ErrorKind::NetworkUnreachable.into()
            )),),
            Notice::NoRoute
        );
        assert!(matches!(
            notice_for(&RuntimeError::Net(NetError::Io(
                std::io::ErrorKind::ConnectionReset.into()
            )),),
            Notice::Unreachable
        ));
        // Another version is not worth trying again.
        assert_eq!(
            notice_for(&RuntimeError::Net(NetError::VersionMismatch)),
            Notice::Version
        );
        assert_eq!(
            notice_for(&RuntimeError::Net(NetError::ServerAuthFailed)),
            Notice::Impostor
        );
        assert!(!Notice::Ended(EndReason::HostClosed).is_error());
        assert!(Notice::Ended(EndReason::Disconnected).is_error());
    }

    #[test]
    fn sharing_audio_that_echoes_mutes_and_gives_the_audio_back_after() {
        // Unmuted: muted while sharing, unmuted after.
        let (guard, set) = echo_step(true, None, false);
        assert_eq!((guard, set), (Some(false), Some(true)));
        assert_eq!(echo_step(true, guard, true), (guard, None));
        assert_eq!(echo_step(false, guard, true), (None, Some(false)));
        // Already muted: stays muted after.
        let (guard, set) = echo_step(true, None, true);
        assert_eq!((guard, set), (Some(true), None));
        assert_eq!(echo_step(false, guard, true), (None, None));
        // Turned on by the user while sharing: left on, then and after.
        assert_eq!(echo_step(true, Some(false), false), (Some(false), None));
        assert_eq!(echo_step(false, Some(false), false), (None, None));
        // Nothing shared: nothing changes.
        assert_eq!(echo_step(false, None, false), (None, None));
        assert_eq!(echo_step(false, None, true), (None, None));
    }

    #[test]
    fn others_coming_and_going_sound_not_the_first_count() {
        assert_eq!(audience_cue(None, 3), None);
        assert_eq!(audience_cue(Some(1), 2), Some(Cue::Joined));
        assert_eq!(audience_cue(Some(2), 1), Some(Cue::Left));
        assert_eq!(audience_cue(Some(2), 2), None);
    }

    #[test]
    fn the_slider_is_squared_into_a_gain() {
        assert_eq!(gain(0), 0.0);
        assert_eq!(gain(100), 1.0);
        assert_eq!(gain(50), 0.25);
        assert_eq!(gain(250), 1.0);
    }

    #[test]
    fn the_shown_rate_counts_the_last_second() {
        let start = Instant::now();
        let mut meter = RateMeter::default();
        for i in 0..90 {
            meter.record(start + Duration::from_millis(i * 1000 / 60));
        }
        let end = start + Duration::from_millis(89 * 1000 / 60);
        assert!((59..=61).contains(&meter.per_second(end)));
        assert_eq!(meter.per_second(end + Duration::from_secs(2)), 0);
    }

    #[test]
    fn the_bitrate_is_measured_over_a_second() {
        let start = Instant::now();
        let mut rate = Bitrate::default();
        assert_eq!(rate.update(start, 0), None);
        assert_eq!(
            rate.update(start + Duration::from_millis(500), 400_000),
            None
        );
        let mbits = rate
            .update(start + Duration::from_secs(1), 1_000_000)
            .unwrap();
        assert!((mbits - 8.0).abs() < 1e-9, "{mbits}");
        assert_eq!(
            rate.update(start + Duration::from_millis(1500), 9_000_000),
            Some(mbits),
            "kept until the next whole second"
        );
    }

    #[test]
    fn the_controls_hide_after_three_quiet_seconds() {
        let start = Instant::now();
        let mut controls = Controls::new(start);
        assert!(controls.visible(start + Duration::from_millis(2900), false));
        assert!(!controls.visible(start + Duration::from_secs(3), false));
        assert!(
            controls.visible(start + Duration::from_secs(10), true),
            "held"
        );
        assert_eq!(
            controls.hide_in(start + Duration::from_secs(1)),
            Some(Duration::from_secs(2))
        );
        controls.poke(start + Duration::from_secs(5));
        assert!(controls.visible(start + Duration::from_secs(7), false));
        assert_eq!(controls.hide_in(start + Duration::from_secs(9)), None);
    }

    fn quiet() -> Notify {
        Arc::new(|_| {})
    }

    #[test]
    fn bad_input_stays_on_the_form() {
        let mut watch = Watch::new("Ana".into(), quiet());
        watch.form.invite = "not an invite".into();
        watch.connect(
            Loudness {
                muted: false,
                volume: 80,
            },
            false,
            BackendPreference::Auto,
        );
        assert!(matches!(watch.phase, Phase::Form));
        assert_eq!(
            watch.form.notice,
            Some(Notice::Invite(InviteError::NotAnInvite))
        );
        assert!(!watch.take_video_reset());
    }

    /// `watch` connecting to `invite`, with the outcome `result` waiting.
    fn connecting_with(watch: &mut Watch, invite: &Invite, result: Result<Connected, Notice>) {
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(result).unwrap();
        watch.phase = Phase::Connecting(Connecting {
            addr: invite.addr,
            generation: 1,
            label: None,
            invite: invite.clone(),
            remember: true,
            result: rx,
        });
    }

    #[test]
    fn a_refused_token_is_told_to_the_recent_list() {
        let invite = Invite::parse(INVITE).unwrap();
        let mut watch = Watch::new("Ana".into(), quiet());
        connecting_with(&mut watch, &invite, Err(Notice::Rejected));
        watch.poll();
        assert!(matches!(watch.phase, Phase::Form));
        assert_eq!(watch.form.notice, Some(Notice::Rejected));
        let outcomes = watch.take_outcomes();
        assert!(
            matches!(&outcomes[..], [Outcome::Refused { token }] if *token == invite.token),
            "{outcomes:?}"
        );
        assert!(watch.take_outcomes().is_empty());

        // Any other failure says nothing about the token.
        connecting_with(&mut watch, &invite, Err(Notice::NoAnswer));
        watch.poll();
        assert!(watch.take_outcomes().is_empty());
    }

    #[test]
    fn a_saved_invite_connects_under_the_form_name() {
        let invite = Invite::parse(INVITE).unwrap();
        let mut watch = Watch::new("   ".into(), quiet());
        let loudness = Loudness {
            muted: false,
            volume: 80,
        };
        watch.connect_saved(
            invite,
            "Bruno".into(),
            loudness,
            false,
            BackendPreference::Auto,
        );
        assert!(matches!(watch.phase, Phase::Form));
        assert_eq!(watch.form.notice, Some(Notice::NameEmpty));
    }
}
