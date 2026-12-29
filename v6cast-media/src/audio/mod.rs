//! Conditional audio capture.
//!
//! The rule from the plan:
//!
//! * **Desktop** ([`CaptureSource::Monitor`]): the full system output, through
//!   a loopback of the default output device. That carries v6cast's own
//!   sound too ([`AudioCapture::includes_own_output`]). Windows' process
//!   loopback could leave v6cast out (exclude mode), but it is not used: it
//!   also leaves out audio of the communications category, such as the other
//!   side of a call, which the system's audio is expected to carry.
//! * **Window** ([`CaptureSource::Window`]): only the audio of that window's
//!   application. When the window cannot be tied to an application, or its
//!   audio cannot be taken apart from the rest, the stream goes on **without
//!   audio**: [`AudioCapture::start`] then returns a silent capture whose
//!   plan says why, not an error. [`AudioCapture::start_system`] sends the
//!   whole system's audio instead, for a user who asks for it.
//!
//! [`AudioCapture::start_auto`] chooses by itself: a monitor sends the
//! system's audio; a window its application's own where that can be taken
//! apart, else the system's ([`SilentReason::falls_back_to_system`]). An
//! application that is merely quiet stays quiet: the system's sound would
//! not be that window's.
//!
//! On Linux (PipeWire, with the `pipewire` feature), [`plan_audio`] makes that
//! decision from plain data (the window's identity and the PipeWire audio
//! nodes), so it is tested without hardware. The ScreenCast portal does not
//! tell which process owns a shared window, so unless the caller supplies a
//! [`WindowIdentity`] (for example the UI lets the user pick the application
//! from [`list_audio_applications`]), window capture is silent.
//!
//! On Windows (WASAPI), [`plan_audio_windows`] decides: a window's process is
//! known from the window ([`window_identity`]), and its audio, with that of
//! its child processes, is taken by process loopback, which needs Windows 11
//! or Windows 10 version 2004 or later ([`PROCESS_LOOPBACK_MIN_BUILD`]).
//! [`AudioCapture::start_auto`] sends the system's audio where it fails.
//! Unlike PipeWire, it also catches sound the application starts later.
//!
//! Samples are 32-bit float, interleaved stereo at 48 kHz ([`SAMPLE_RATE`],
//! [`CHANNELS`]); PipeWire and Windows convert whatever the source produces.
//!
//! [`opus`] encodes them for the network, in 10 ms frames, and decodes them
//! on the viewer; [`playback`] plays them on the viewer's output device.
//! [`ogg`] reads the application's own sounds, kept as Ogg Opus files.

#[cfg(all(target_os = "linux", feature = "pipewire"))]
mod linux;
#[cfg(all(target_os = "linux", feature = "pipewire"))]
mod linux_play;
pub mod ogg;
pub mod opus;
pub mod playback;
#[cfg(windows)]
#[allow(unsafe_code)]
mod win;
#[cfg(windows)]
#[allow(unsafe_code)]
mod win_play;

use std::time::Duration;

use thiserror::Error;

use crate::capture::{CaptureSource, MediaEpoch, SourceId};

/// Sample rate of captured audio.
pub const SAMPLE_RATE: u32 = 48_000;
/// Channels of captured audio (interleaved).
pub const CHANNELS: u32 = 2;

/// The first Windows build where process loopback is tried: Windows 10
/// version 2004 (build 19041), so Windows 10 22H2 has it too. Microsoft's
/// documentation gives build 20348 (Windows Server 2022), but OBS Studio
/// uses it from 19041 too. Where it fails all the same, a shared window
/// sends the system's audio ([`AudioCapture::start_auto`]).
pub const PROCESS_LOOPBACK_MIN_BUILD: u32 = 19_041;

/// PipeWire `media.class` of an application's playback stream.
pub const CLASS_APP_OUTPUT: &str = "Stream/Output/Audio";
/// PipeWire `media.class` of a sink (speakers, headphones).
pub const CLASS_SINK: &str = "Audio/Sink";

/// One PipeWire audio node, as seen in the registry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioNode {
    pub id: u32,
    /// `object.serial`, used to target the node.
    pub serial: Option<u64>,
    pub media_class: String,
    pub node_name: Option<String>,
    pub app_name: Option<String>,
    pub app_id: Option<String>,
    pub process_id: Option<u32>,
    pub process_binary: Option<String>,
}

impl AudioNode {
    fn is_app_output(&self) -> bool {
        self.media_class == CLASS_APP_OUTPUT
    }
}

/// What is known about the shared window's application.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowIdentity {
    pub process_id: Option<u32>,
    /// Desktop application id (`org.mozilla.firefox`) or executable name.
    pub app_id: Option<String>,
}

/// Why no audio is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SilentReason {
    /// The window could not be tied to an application.
    UnknownWindowOwner,
    /// The application has no audio stream right now.
    ApplicationIsQuiet,
    /// No output device to loop back from.
    NoSink,
    /// Audio capture is not available in this build or on this platform.
    Unsupported,
    /// PipeWire could not be reached or refused the stream.
    PipeWire(String),
    /// A window's own audio needs process loopback, which this Windows
    /// version lacks (Windows 10 before version 2004, build 19041).
    NeedsNewerWindows,
    /// Windows audio (WASAPI) refused the stream.
    Wasapi(String),
}

impl SilentReason {
    /// Whether a window whose own audio is silent for this reason should
    /// send the system's instead ([`AudioCapture::start_auto`]): yes when
    /// its audio cannot be taken apart (unknown owner, an older Windows, a
    /// refused process loopback); no when the application is only quiet.
    pub fn falls_back_to_system(&self) -> bool {
        !matches!(self, Self::ApplicationIsQuiet)
    }
}

impl std::fmt::Display for SilentReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownWindowOwner => {
                f.write_str("the window could not be tied to an application")
            }
            Self::ApplicationIsQuiet => f.write_str("the window's application plays no audio"),
            Self::NoSink => f.write_str("there is no output device to capture"),
            Self::Unsupported => {
                f.write_str("audio capture is not available in this build or on this platform")
            }
            Self::PipeWire(e) => write!(f, "PipeWire: {e}"),
            Self::NeedsNewerWindows => {
                f.write_str("a window's own audio needs Windows 10 version 2004 or later")
            }
            Self::Wasapi(e) => write!(f, "Windows audio: {e}"),
        }
    }
}

/// The decision of [`plan_audio`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioPlan {
    /// Everything the default output device plays.
    SystemLoopback,
    /// These application streams (an app may have several), mixed together.
    Application {
        nodes: Vec<AudioNode>,
    },
    /// This process and its child processes (Windows process loopback).
    Process {
        process_id: u32,
    },
    Silent(SilentReason),
}

fn normalize(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

/// Last component of a reverse-DNS app id (`org.mozilla.firefox` -> `firefox`).
fn short_app_id(app_id: &str) -> String {
    normalize(app_id.rsplit('.').next().unwrap_or(app_id))
}

/// Whether `node` belongs to the window's application.
///
/// The process id is the strongest match. Names are a fallback because
/// browsers and Electron apps play sound from a helper process whose id
/// differs from the window's.
fn belongs_to(node: &AudioNode, window: &WindowIdentity) -> bool {
    if let (Some(pid), Some(node_pid)) = (window.process_id, node.process_id) {
        if pid == node_pid {
            return true;
        }
    }
    let Some(app) = window.app_id.as_deref() else {
        return false;
    };
    let (full, short) = (normalize(app), short_app_id(app));
    [&node.app_id, &node.process_binary, &node.app_name]
        .into_iter()
        .flatten()
        .map(|name| normalize(name))
        .any(|name| name == full || name == short || short_app_id(&name) == short)
}

/// Decides what audio to capture. See the module docs for the rules.
pub fn plan_audio(
    source: CaptureSource,
    window: Option<&WindowIdentity>,
    nodes: &[AudioNode],
) -> AudioPlan {
    match source {
        CaptureSource::Monitor => {
            if nodes.iter().any(|n| n.media_class == CLASS_SINK) {
                AudioPlan::SystemLoopback
            } else {
                AudioPlan::Silent(SilentReason::NoSink)
            }
        }
        CaptureSource::Window => {
            let Some(window) = window.filter(|w| w.process_id.is_some() || w.app_id.is_some())
            else {
                return AudioPlan::Silent(SilentReason::UnknownWindowOwner);
            };
            let mut streams: Vec<AudioNode> = nodes
                .iter()
                .filter(|n| n.is_app_output() && belongs_to(n, window))
                .cloned()
                .collect();
            if streams.is_empty() {
                return AudioPlan::Silent(SilentReason::ApplicationIsQuiet);
            }
            streams.sort_by_key(|n| n.id);
            AudioPlan::Application { nodes: streams }
        }
    }
}

/// Decides what audio to capture on Windows, given the Windows build number
/// (`None` when unknown: process loopback is then tried).
pub fn plan_audio_windows(
    source: CaptureSource,
    window: Option<&WindowIdentity>,
    build: Option<u32>,
) -> AudioPlan {
    match source {
        CaptureSource::Monitor => AudioPlan::SystemLoopback,
        CaptureSource::Window => {
            let Some(process_id) = window.and_then(|w| w.process_id) else {
                return AudioPlan::Silent(SilentReason::UnknownWindowOwner);
            };
            if build.is_some_and(|b| b < PROCESS_LOOPBACK_MIN_BUILD) {
                return AudioPlan::Silent(SilentReason::NeedsNewerWindows);
            }
            AudioPlan::Process { process_id }
        }
    }
}

/// Whether a window's own audio can be taken apart from the rest here:
/// Windows with process loopback ([`PROCESS_LOOPBACK_MIN_BUILD`]; an
/// unknown build is tried). Elsewhere a shared window's application is not
/// known ([`window_identity`] gives none), so no.
pub fn window_audio_supported() -> bool {
    #[cfg(windows)]
    {
        crate::mf::system::build_number().is_none_or(|b| b >= PROCESS_LOOPBACK_MIN_BUILD)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// The application behind a window of [`crate::capture::list_sources`], for
/// [`AudioCapture::start`]. Windows only; `None` elsewhere, or when the
/// window is gone.
pub fn window_identity(id: SourceId) -> Option<WindowIdentity> {
    #[cfg(windows)]
    {
        win::window_process(id).map(|pid| WindowIdentity {
            process_id: Some(pid),
            app_id: None,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = id;
        None
    }
}

/// Applications that are playing audio right now, one entry per stream.
/// Meant for a UI that lets the user tie a shared window to its audio.
pub fn list_audio_applications() -> Result<Vec<AudioNode>, AudioError> {
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    {
        Ok(linux::audio_nodes()?
            .into_iter()
            .filter(AudioNode::is_app_output)
            .collect())
    }
    #[cfg(not(all(target_os = "linux", feature = "pipewire")))]
    {
        Err(AudioError::Unsupported)
    }
}

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("audio is not available in this build or on this platform")]
    Unsupported,
    #[error("PipeWire error: {0}")]
    PipeWire(String),
    #[error("Windows audio error: {0}")]
    Wasapi(String),
}

/// Captured samples from one source stream.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioChunk {
    /// Index of the source in the plan (0 for the system loopback).
    pub source: usize,
    /// Interleaved stereo f32 samples.
    pub samples: Vec<f32>,
    /// Microseconds since the session's [`MediaEpoch`], monotonic.
    pub timestamp_us: u64,
}

/// Adds `src` into `dst` sample by sample, clamping to [-1, 1]. Use it to mix
/// the chunks of several application streams.
pub fn mix_into(dst: &mut [f32], src: &[f32]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d = (*d + *s).clamp(-1.0, 1.0);
    }
}

#[cfg(all(target_os = "linux", feature = "pipewire"))]
use linux::AudioSession;
#[cfg(windows)]
use win::AudioSession;

/// Audio that goes with a capture. Silent captures yield no chunks.
pub struct AudioCapture {
    plan: AudioPlan,
    #[cfg(any(windows, all(target_os = "linux", feature = "pipewire")))]
    session: Option<AudioSession>,
}

impl AudioCapture {
    /// Captures what [`plan_audio`] decides for `source` and `window`. Never
    /// fails because audio is impossible: it returns a silent capture whose
    /// [`AudioCapture::plan`] says why.
    ///
    /// Timestamps count from an epoch taken now; use
    /// [`AudioCapture::start_with_epoch`] to share the video capture's epoch.
    pub fn start(source: CaptureSource, window: Option<&WindowIdentity>) -> Self {
        Self::start_with_epoch(source, window, MediaEpoch::now())
    }

    /// Like [`AudioCapture::start`], with timestamps counted from `epoch`. Give
    /// the video capture the same epoch (`CaptureRequest::epoch`) for lip-sync,
    /// and create it right before both captures start.
    pub fn start_with_epoch(
        source: CaptureSource,
        window: Option<&WindowIdentity>,
        epoch: MediaEpoch,
    ) -> Self {
        #[cfg(all(target_os = "linux", feature = "pipewire"))]
        {
            let nodes = match linux::audio_nodes() {
                Ok(nodes) => nodes,
                Err(e) => return Self::silent(SilentReason::PipeWire(e.to_string())),
            };
            Self::run(plan_audio(source, window, &nodes), epoch)
        }
        #[cfg(windows)]
        {
            let build = crate::mf::system::build_number();
            Self::run(plan_audio_windows(source, window, build), epoch)
        }
        #[cfg(not(any(windows, all(target_os = "linux", feature = "pipewire"))))]
        {
            let _ = (source, window, epoch);
            Self::silent(SilentReason::Unsupported)
        }
    }

    /// The audio that goes with `source`, chosen by itself: the system's for
    /// a monitor; for a window, its application's own where it can be taken
    /// apart, else the system's. Timestamps count from `epoch`.
    pub fn start_auto(
        source: CaptureSource,
        window: Option<&WindowIdentity>,
        epoch: MediaEpoch,
    ) -> Self {
        let own = Self::start_with_epoch(source, window, epoch);
        match own.plan() {
            AudioPlan::Silent(reason)
                if source == CaptureSource::Window && reason.falls_back_to_system() =>
            {
                tracing::info!(
                    "the window's own audio cannot be sent ({reason}): sending the system's"
                );
                Self::start_system(epoch)
            }
            _ => own,
        }
    }

    /// The whole system's audio (everything the default output device
    /// plays), whatever is shared: for a user who wants a window's sound
    /// where it cannot be taken alone. Timestamps count from `epoch`.
    pub fn start_system(epoch: MediaEpoch) -> Self {
        Self::start_with_epoch(CaptureSource::Monitor, None, epoch)
    }

    #[cfg(any(windows, all(target_os = "linux", feature = "pipewire")))]
    fn run(plan: AudioPlan, epoch: MediaEpoch) -> Self {
        if let AudioPlan::Silent(reason) = plan {
            return Self::silent(reason);
        }
        match AudioSession::start(&plan, epoch) {
            Ok(session) => Self {
                plan,
                session: Some(session),
            },
            Err(e) => Self::silent(match e {
                AudioError::Wasapi(e)
                    if plan == AudioPlan::SystemLoopback && e.starts_with("no output device") =>
                {
                    SilentReason::NoSink
                }
                AudioError::Wasapi(e) => SilentReason::Wasapi(e),
                e => SilentReason::PipeWire(e.to_string()),
            }),
        }
    }

    fn silent(reason: SilentReason) -> Self {
        tracing::info!("sending without audio: {reason}");
        Self {
            plan: AudioPlan::Silent(reason),
            #[cfg(any(windows, all(target_os = "linux", feature = "pipewire")))]
            session: None,
        }
    }

    pub fn plan(&self) -> &AudioPlan {
        &self.plan
    }

    /// Whether the audio carries what this process itself plays: its sounds,
    /// and the audio of a stream it shows. The system loopback does, on Linux
    /// and Windows alike; a viewer that hears it would hear its own audio come
    /// back, and two computers that watch each other would echo.
    pub fn includes_own_output(&self) -> bool {
        self.plan == AudioPlan::SystemLoopback
    }

    pub fn is_silent(&self) -> bool {
        matches!(self.plan, AudioPlan::Silent(_))
    }

    /// Next chunk, or `None` when silent or nothing arrived within `timeout`.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<AudioChunk> {
        #[cfg(any(windows, all(target_os = "linux", feature = "pipewire")))]
        {
            self.session.as_ref()?.recv_timeout(timeout)
        }
        #[cfg(not(any(windows, all(target_os = "linux", feature = "pipewire"))))]
        {
            let _ = timeout;
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_falls_back_to_the_system_only_when_its_audio_cannot_be_taken_apart() {
        for reason in [
            SilentReason::UnknownWindowOwner,
            SilentReason::NeedsNewerWindows,
            SilentReason::Wasapi("refused".into()),
            SilentReason::PipeWire("gone".into()),
        ] {
            assert!(reason.falls_back_to_system(), "{reason}");
        }
        assert!(!SilentReason::ApplicationIsQuiet.falls_back_to_system());
    }

    #[test]
    fn auto_audio_is_silent_where_there_is_no_capture() {
        // Without a backend (this build), both the window's own and the
        // system's are unsupported: the fallback still ends silent.
        if cfg!(any(windows, feature = "pipewire")) {
            return;
        }
        let audio = AudioCapture::start_auto(CaptureSource::Window, None, MediaEpoch::now());
        assert_eq!(audio.plan(), &AudioPlan::Silent(SilentReason::Unsupported));
        assert!(!audio.includes_own_output());
    }

    fn sink(id: u32) -> AudioNode {
        AudioNode {
            id,
            media_class: CLASS_SINK.into(),
            node_name: Some("alsa_output.pci".into()),
            ..Default::default()
        }
    }

    fn app(id: u32, pid: u32, binary: &str, name: &str) -> AudioNode {
        AudioNode {
            id,
            serial: Some(u64::from(id) + 1000),
            media_class: CLASS_APP_OUTPUT.into(),
            app_name: Some(name.into()),
            process_id: Some(pid),
            process_binary: Some(binary.into()),
            ..Default::default()
        }
    }

    fn nodes() -> Vec<AudioNode> {
        vec![
            sink(30),
            app(41, 1200, "firefox", "Firefox"),
            app(42, 1201, "firefox", "Firefox"),
            app(50, 2000, "spotify", "Spotify"),
            // A capture stream of another program, never a playback match.
            AudioNode {
                id: 60,
                media_class: "Stream/Input/Audio".into(),
                process_id: Some(3000),
                process_binary: Some("obs".into()),
                ..Default::default()
            },
        ]
    }

    fn ids(plan: &AudioPlan) -> Vec<u32> {
        match plan {
            AudioPlan::Application { nodes } => nodes.iter().map(|n| n.id).collect(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn desktop_takes_the_system_loopback() {
        assert_eq!(
            plan_audio(CaptureSource::Monitor, None, &nodes()),
            AudioPlan::SystemLoopback
        );
        // Window identity does not matter for a monitor.
        let w = WindowIdentity {
            process_id: Some(2000),
            app_id: None,
        };
        assert_eq!(
            plan_audio(CaptureSource::Monitor, Some(&w), &nodes()),
            AudioPlan::SystemLoopback
        );
        assert_eq!(
            plan_audio(CaptureSource::Monitor, None, &[]),
            AudioPlan::Silent(SilentReason::NoSink)
        );
    }

    #[test]
    fn window_matches_its_process() {
        let w = WindowIdentity {
            process_id: Some(2000),
            app_id: None,
        };
        let plan = plan_audio(CaptureSource::Window, Some(&w), &nodes());
        assert_eq!(ids(&plan), vec![50]);
    }

    #[test]
    fn window_matches_helper_processes_by_name() {
        // The browser window's pid is not the audio process's pid.
        let w = WindowIdentity {
            process_id: Some(1100),
            app_id: Some("org.mozilla.firefox".into()),
        };
        let plan = plan_audio(CaptureSource::Window, Some(&w), &nodes());
        assert_eq!(ids(&plan), vec![41, 42]);
        let w = WindowIdentity {
            process_id: None,
            app_id: Some("Spotify".into()),
        };
        assert_eq!(
            ids(&plan_audio(CaptureSource::Window, Some(&w), &nodes())),
            vec![50]
        );
    }

    #[test]
    fn window_without_sound_or_owner_is_silent() {
        let quiet = WindowIdentity {
            process_id: Some(4242),
            app_id: Some("org.gnome.TextEditor".into()),
        };
        assert_eq!(
            plan_audio(CaptureSource::Window, Some(&quiet), &nodes()),
            AudioPlan::Silent(SilentReason::ApplicationIsQuiet)
        );
        assert_eq!(
            plan_audio(CaptureSource::Window, None, &nodes()),
            AudioPlan::Silent(SilentReason::UnknownWindowOwner)
        );
        assert_eq!(
            plan_audio(
                CaptureSource::Window,
                Some(&WindowIdentity::default()),
                &nodes()
            ),
            AudioPlan::Silent(SilentReason::UnknownWindowOwner)
        );
        // Recording programs are never treated as the window's audio.
        let obs = WindowIdentity {
            process_id: Some(3000),
            app_id: Some("obs".into()),
        };
        assert_eq!(
            plan_audio(CaptureSource::Window, Some(&obs), &nodes()),
            AudioPlan::Silent(SilentReason::ApplicationIsQuiet)
        );
    }

    #[test]
    fn names_do_not_match_by_substring() {
        let w = WindowIdentity {
            process_id: None,
            app_id: Some("fire".into()),
        };
        assert_eq!(
            plan_audio(CaptureSource::Window, Some(&w), &nodes()),
            AudioPlan::Silent(SilentReason::ApplicationIsQuiet)
        );
    }

    #[test]
    fn mixing_adds_and_clamps() {
        let mut a = vec![0.25, -0.5, 0.9, -0.9];
        mix_into(&mut a, &[0.25, -0.25, 0.5, -0.5, 7.0]);
        assert_eq!(a, vec![0.5, -0.75, 1.0, -1.0]);
    }

    #[test]
    fn windows_takes_the_system_or_the_windows_process() {
        let w = WindowIdentity {
            process_id: Some(4242),
            app_id: None,
        };
        assert_eq!(
            plan_audio_windows(CaptureSource::Monitor, Some(&w), Some(19045)),
            AudioPlan::SystemLoopback
        );
        assert_eq!(
            plan_audio_windows(CaptureSource::Window, Some(&w), Some(22631)),
            AudioPlan::Process { process_id: 4242 }
        );
        assert_eq!(
            plan_audio_windows(CaptureSource::Window, Some(&w), Some(20348)),
            AudioPlan::Process { process_id: 4242 }
        );
        // Windows 10 22H2 and 2004, before the build Microsoft documents.
        assert_eq!(
            plan_audio_windows(CaptureSource::Window, Some(&w), Some(19045)),
            AudioPlan::Process { process_id: 4242 }
        );
        assert_eq!(
            plan_audio_windows(CaptureSource::Window, Some(&w), Some(19041)),
            AudioPlan::Process { process_id: 4242 }
        );
        // Unknown build: try, and let Windows refuse.
        assert_eq!(
            plan_audio_windows(CaptureSource::Window, Some(&w), None),
            AudioPlan::Process { process_id: 4242 }
        );
    }

    #[test]
    fn windows_10_before_2004_sends_a_window_without_its_own_audio() {
        let w = WindowIdentity {
            process_id: Some(4242),
            app_id: None,
        };
        assert_eq!(
            plan_audio_windows(CaptureSource::Window, Some(&w), Some(18363)),
            AudioPlan::Silent(SilentReason::NeedsNewerWindows)
        );
        assert_eq!(
            plan_audio_windows(CaptureSource::Window, Some(&w), Some(19040)),
            AudioPlan::Silent(SilentReason::NeedsNewerWindows)
        );
        assert_eq!(
            plan_audio_windows(CaptureSource::Window, None, Some(22631)),
            AudioPlan::Silent(SilentReason::UnknownWindowOwner)
        );
        let named_only = WindowIdentity {
            process_id: None,
            app_id: Some("spotify".into()),
        };
        assert_eq!(
            plan_audio_windows(CaptureSource::Window, Some(&named_only), Some(22631)),
            AudioPlan::Silent(SilentReason::UnknownWindowOwner)
        );
    }

    #[test]
    fn reasons_read_as_sentences() {
        assert_eq!(
            SilentReason::NeedsNewerWindows.to_string(),
            "a window's own audio needs Windows 10 version 2004 or later"
        );
        assert_eq!(
            SilentReason::Wasapi("x".into()).to_string(),
            "Windows audio: x"
        );
    }

    #[cfg(not(any(windows, all(target_os = "linux", feature = "pipewire"))))]
    #[test]
    fn builds_without_capture_send_silently() {
        let audio = AudioCapture::start(CaptureSource::Monitor, None);
        assert!(audio.is_silent());
        assert_eq!(audio.plan(), &AudioPlan::Silent(SilentReason::Unsupported));
        assert_eq!(audio.recv_timeout(Duration::from_millis(1)), None);
        assert!(matches!(
            list_audio_applications(),
            Err(AudioError::Unsupported)
        ));
    }
}
