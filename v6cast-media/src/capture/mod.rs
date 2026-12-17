//! Screen and window capture.
//!
//! On Linux with the `pipewire` feature, [`ScreenCapture::start`] asks the XDG
//! Desktop Portal (ScreenCast) for a monitor or a window, which shows the
//! desktop's own picker, then reads frames from the PipeWire stream the portal
//! hands over. Frames arrive as [`CapturedFrame`]s: I420, already scaled to the
//! requested [`OutputSize`], with a monotonic timestamp.
//!
//! On Windows there is no such dialog: [`list_sources`] lists the monitors
//! and windows, and [`CaptureRequest::source_id`] names one (the primary
//! monitor by default). A monitor is captured with DXGI Desktop Duplication,
//! which draws nothing around it; when that fails, and for a window, with
//! Windows Graphics Capture, under which Windows 10 draws a yellow border
//! around the source (Windows 11 lets the capture turn it off).
//!
//! Everywhere else `start` returns [`CaptureError::Unsupported`]; the pure
//! parts (pixel conversion, scaling, timestamps) are available on every
//! platform.

mod convert;
#[cfg(all(target_os = "linux", feature = "pipewire"))]
mod linux;
#[cfg(any(windows, test))]
mod pointer;
#[cfg(any(windows, test))]
mod throttle;
mod thumbnail;
#[cfg(windows)]
#[allow(unsafe_code)]
mod win;

#[cfg(all(target_os = "linux", feature = "pipewire"))]
use linux::Session as Backend;
#[cfg(windows)]
use win::Session as Backend;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use thiserror::Error;

pub use convert::{to_i420, PixelLayout, RawImage};
pub use thumbnail::{thumbnail, Thumbnail};

use crate::frame::{FrameError, YuvFrame};
use crate::scale::{fit_preset, Alignment, Preset, Resolution, ScaleError};

/// What to capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CaptureSource {
    /// A whole monitor (the "Desktop Inteiro" mode, with system audio).
    Monitor,
    /// A single window (application audio only, when possible).
    Window,
}

/// Size of the delivered frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputSize {
    /// Capture size, shrunk to the 2.5K ceiling if larger.
    Native(Alignment),
    /// Scaled into a preset's box, aspect ratio kept.
    Preset(Preset, Alignment),
}

impl OutputSize {
    /// Encoded size for a capture of `source` size.
    pub fn for_source(self, source: Resolution) -> Result<Resolution, ScaleError> {
        match self {
            OutputSize::Native(a) => fit_preset(source, Preset::Native, a),
            OutputSize::Preset(p, a) => fit_preset(source, p, a),
        }
    }
}

/// Parameters of a capture session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureRequest {
    pub source: CaptureSource,
    /// Draw the mouse cursor into the frames.
    pub show_cursor: bool,
    pub output: OutputSize,
    /// Which monitor or window, from [`list_sources`] (Windows). `None`: the
    /// primary monitor; a window must be named. Linux ignores it: the
    /// portal dialog asks.
    pub source_id: Option<SourceId>,
    /// Windows: capture a monitor with Windows Graphics Capture even when
    /// Desktop Duplication works, to test the fallback (Windows 10 then
    /// draws its yellow border around the monitor).
    pub force_graphics_capture: bool,
    /// Time origin of the timestamps. Give the same epoch to the video
    /// capture and to [`crate::audio::AudioCapture::start_with_epoch`] so audio
    /// and video timestamps can be compared (lip-sync). `None`: the first frame
    /// is time zero.
    ///
    /// Create the epoch right before starting the two captures, not earlier:
    /// every timestamp counts from it, so time spent before (a settings
    /// screen, a connection) only inflates them. [`ScreenCapture::start`] also
    /// waits for the portal dialog, so the time the user takes there is
    /// counted too; it shifts audio and video alike and does not affect sync.
    /// Without an audio capture to share it with, leave it `None`.
    pub epoch: Option<MediaEpoch>,
}

impl CaptureRequest {
    pub fn new(source: CaptureSource, output: OutputSize) -> Self {
        Self {
            source,
            show_cursor: true,
            output,
            source_id: None,
            force_graphics_capture: false,
            epoch: None,
        }
    }
}

/// Shared time origin for the audio and video of one session. Create it right
/// before both captures start (see [`CaptureRequest::epoch`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaEpoch(Instant);

impl MediaEpoch {
    /// An epoch starting now.
    pub fn now() -> Self {
        Self(Instant::now())
    }

    pub fn at(instant: Instant) -> Self {
        Self(instant)
    }

    pub fn instant(self) -> Instant {
        self.0
    }
}

/// What is being captured, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureInfo {
    /// Source type the user picked (the portal may offer both kinds).
    pub source: CaptureSource,
    /// How: `portal + PipeWire`, `Desktop Duplication` or `Windows Graphics
    /// Capture`.
    pub method: &'static str,
    /// The monitor's model (or device name) or the window's title
    /// (Windows); see [`SourceEntry::label`]. A window title can hold
    /// personal details: show it to the user, keep it out of logs that leave
    /// the machine.
    pub name: Option<String>,
    /// PipeWire node of the stream (Linux).
    pub node_id: Option<u32>,
    /// Size reported when the capture started, if any. The frames' own size
    /// wins.
    pub size: Option<Resolution>,
    /// Whether Windows draws its yellow border around the source; `None`
    /// where there is no such border.
    pub border: Option<bool>,
    /// Why the method is not the usual one for this source, for example
    /// Desktop Duplication's error before Windows Graphics Capture took over.
    pub fallback_reason: Option<String>,
    /// Windows Graphics Capture on Windows 11 24H2 and later: the shortest
    /// time Windows leaves between two frames, before and after the capture
    /// asked for less.
    pub frame_interval: Option<FrameInterval>,
}

/// The shortest time Windows Graphics Capture leaves between two frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameInterval {
    /// Windows' default.
    pub default: Duration,
    /// What it is now: shorter when Windows took the capture's request.
    pub now: Duration,
}

/// Identifies a monitor or a window of [`list_sources`] for the lifetime of
/// that monitor or window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceId(pub u64);

/// A monitor or a window that can be captured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceEntry {
    pub id: SourceId,
    pub kind: CaptureSource,
    /// A monitor's device name (`\\.\DISPLAY1`) or a window's title. A
    /// title can hold personal details; see [`CaptureInfo::name`].
    pub name: String,
    /// A monitor's name as the monitor gives it (`AOC 24G2W1G4`), when
    /// Windows knows it. Two monitors of one model get their display number
    /// after it (`AOC 24G2W1G4 (2)`).
    pub model: Option<String>,
    /// Size in pixels, when known.
    pub size: Option<Resolution>,
    /// The primary monitor.
    pub primary: bool,
    /// A minimized window: it sends no frames until it is restored.
    pub minimized: bool,
}

impl SourceEntry {
    /// The name to show: a monitor's model when known, else [`Self::name`].
    pub fn label(&self) -> &str {
        self.model.as_deref().unwrap_or(&self.name)
    }
}

/// Adds the display number (`\\.\DISPLAY2` → `(2)`) to the models that
/// more than one monitor in `list` shares, so each reads apart.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn tell_models_apart(list: &mut [SourceEntry]) {
    let shared: Vec<String> = list
        .iter()
        .filter_map(|e| e.model.clone())
        .filter(|m| list.iter().filter(|e| e.model.as_ref() == Some(m)).count() > 1)
        .collect();
    for entry in list.iter_mut() {
        let Some(model) = &entry.model else { continue };
        if !shared.contains(model) {
            continue;
        }
        let number = entry
            .name
            .trim_start_matches(|c: char| !c.is_ascii_digit())
            .to_owned();
        if !number.is_empty() {
            entry.model = Some(format!("{model} ({number})"));
        }
    }
}

/// The monitors (primary first) and then the windows that can be captured,
/// for a program to offer the choice. Windows only; elsewhere the desktop's
/// own dialog chooses and this returns [`CaptureError::Unsupported`].
pub fn list_sources() -> Result<Vec<SourceEntry>, CaptureError> {
    #[cfg(windows)]
    {
        win::list_sources()
    }
    #[cfg(not(windows))]
    {
        Err(CaptureError::Unsupported)
    }
}

/// The entry `choice` names: its number in `list` counting from 1, or a part
/// of a window's title (case-insensitive; a title equal to `choice` wins
/// over titles that only contain it).
pub fn pick_source<'a>(list: &'a [SourceEntry], choice: &str) -> Result<&'a SourceEntry, String> {
    let choice = choice.trim();
    if let Ok(n) = choice.parse::<usize>() {
        return n
            .checked_sub(1)
            .and_then(|i| list.get(i))
            .ok_or_else(|| format!("there is no source {n}: the list has {}", list.len()));
    }
    let wanted = choice.to_lowercase();
    if wanted.is_empty() {
        return Err("name a source by its number or a part of a window's title".into());
    }
    let numbered = || {
        list.iter()
            .enumerate()
            .filter(|(_, e)| e.kind == CaptureSource::Window)
    };
    let exact: Vec<_> = numbered()
        .filter(|(_, e)| e.name.to_lowercase() == wanted)
        .collect();
    let matches = if exact.is_empty() {
        numbered()
            .filter(|(_, e)| e.name.to_lowercase().contains(&wanted))
            .collect()
    } else {
        exact
    };
    match matches.as_slice() {
        [(_, entry)] => Ok(entry),
        [] => Err(format!("no window title contains \"{choice}\"")),
        several => Err(format!(
            "{} windows match \"{choice}\" (numbers {}): pick one by its number",
            several.len(),
            several
                .iter()
                .map(|(i, _)| (i + 1).to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// One captured frame.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub frame: YuvFrame,
    /// Size of the captured image before scaling.
    pub source_size: Resolution,
    /// Microseconds since the request's epoch (by default the first frame of
    /// the session), from a monotonic clock; strictly increasing.
    pub timestamp_us: u64,
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("screen capture is not available in this build or on this platform")]
    Unsupported,
    #[error("the user cancelled the screen sharing dialog")]
    Cancelled,
    #[error("XDG Desktop Portal error: {0}")]
    Portal(String),
    #[error("PipeWire error: {0}")]
    PipeWire(String),
    #[error("Windows capture error: {0}")]
    Windows(String),
    #[error("{0}")]
    NoSource(String),
    #[error("bad captured frame: {0}")]
    BadFrame(&'static str),
    #[error("bad frame size: {0}")]
    Frame(#[from] FrameError),
    #[error("cannot scale the captured frame: {0}")]
    Scale(#[from] ScaleError),
    #[error("no frame within the timeout")]
    Timeout,
    #[error("the capture stream ended")]
    Closed,
}

/// Monotonic, strictly increasing frame timestamps in microseconds.
#[derive(Debug, Clone, Default)]
pub struct FrameClock {
    start: Option<Instant>,
    last_us: Option<u64>,
}

impl FrameClock {
    /// A clock whose timestamps count from `epoch`, so clocks sharing an epoch
    /// produce comparable timestamps. Instants before the epoch stamp as 0.
    pub fn with_epoch(epoch: MediaEpoch) -> Self {
        Self {
            start: Some(epoch.0),
            last_us: None,
        }
    }

    /// Timestamp for a frame captured at `now`, in microseconds since the
    /// epoch (by default the first frame); a frame that arrives at the same
    /// microsecond as the previous one gets +1.
    pub fn stamp(&mut self, now: Instant) -> u64 {
        let start = *self.start.get_or_insert(now);
        let us = now.saturating_duration_since(start).as_micros();
        let us = u64::try_from(us).unwrap_or(u64::MAX);
        let us = match self.last_us {
            Some(last) if us <= last => last.saturating_add(1),
            _ => us,
        };
        self.last_us = Some(us);
        us
    }
}

/// What the stream negotiated with the compositor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Negotiated {
    /// Frame rate as a fraction; `0/1` means variable (frames come when the
    /// screen changes).
    pub framerate: (u32, u32),
    /// The most frames per second the compositor will send; `0/1` when it
    /// did not say.
    pub max_framerate: (u32, u32),
}

/// Live counters of a capture session, shared with other threads (see
/// [`ScreenCapture::counters`]). They tell where frames are lost: a
/// compositor that sends few frames shows a low `delivered` rate, a
/// conversion that cannot keep up shows long conversion times.
#[derive(Debug, Default)]
pub struct CaptureCounters {
    delivered: AtomicU64,
    converted: AtomicU64,
    dropped: AtomicU64,
    convert_us_total: AtomicU64,
    convert_us_max: AtomicU64,
    copy_us_total: AtomicU64,
    copy_us_max: AtomicU64,
    negotiated: Mutex<Option<Negotiated>>,
    buffer_kind: Mutex<Option<&'static str>>,
}

/// A reading of [`CaptureCounters`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptureStats {
    /// Buffers the compositor delivered.
    pub delivered: u64,
    /// Of those, frames converted to I420.
    pub converted: u64,
    /// Converted frames dropped because the consumer's queue was full.
    pub dropped: u64,
    /// Time spent converting, in total.
    pub convert_total: Duration,
    /// The longest conversion since the previous reading.
    pub convert_max: Duration,
    /// Time spent copying images from the GPU to memory before converting
    /// them (Windows; included in `convert_total`), in total.
    pub copy_total: Duration,
    /// The longest copy since the previous reading.
    pub copy_max: Duration,
    pub negotiated: Option<Negotiated>,
    /// How the compositor shares the pixels: `MemPtr`, `MemFd` or `DmaBuf`
    /// (PipeWire), `D3D11 texture` (Windows).
    pub buffer_kind: Option<&'static str>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl CaptureCounters {
    pub fn new() -> Self {
        Self::default()
    }

    /// A buffer came from the compositor.
    pub fn on_delivered(&self) {
        self.delivered.fetch_add(1, Ordering::Relaxed);
    }

    /// A frame was converted in `took`.
    pub fn on_converted(&self, took: Duration) {
        let us = u64::try_from(took.as_micros()).unwrap_or(u64::MAX);
        self.converted.fetch_add(1, Ordering::Relaxed);
        self.convert_us_total.fetch_add(us, Ordering::Relaxed);
        self.convert_us_max.fetch_max(us, Ordering::Relaxed);
    }

    /// An image was copied from the GPU to memory in `took` (part of the
    /// conversion time).
    pub fn on_copied(&self, took: Duration) {
        let us = u64::try_from(took.as_micros()).unwrap_or(u64::MAX);
        self.copy_us_total.fetch_add(us, Ordering::Relaxed);
        self.copy_us_max.fetch_max(us, Ordering::Relaxed);
    }

    /// A converted frame found the consumer's queue full.
    pub fn on_dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_negotiated(&self, negotiated: Negotiated) {
        *lock(&self.negotiated) = Some(negotiated);
    }

    pub fn set_buffer_kind(&self, kind: &'static str) {
        let mut slot = lock(&self.buffer_kind);
        if *slot != Some(kind) {
            *slot = Some(kind);
        }
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// The counters now; the longest conversion starts again from zero.
    pub fn read(&self) -> CaptureStats {
        CaptureStats {
            delivered: self.delivered.load(Ordering::Relaxed),
            converted: self.converted.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            convert_total: Duration::from_micros(self.convert_us_total.load(Ordering::Relaxed)),
            convert_max: Duration::from_micros(self.convert_us_max.swap(0, Ordering::Relaxed)),
            copy_total: Duration::from_micros(self.copy_us_total.load(Ordering::Relaxed)),
            copy_max: Duration::from_micros(self.copy_us_max.swap(0, Ordering::Relaxed)),
            negotiated: *lock(&self.negotiated),
            buffer_kind: *lock(&self.buffer_kind),
        }
    }
}

/// A running capture session. Dropping it stops the stream and closes the
/// portal session.
pub struct ScreenCapture {
    #[cfg(any(all(target_os = "linux", feature = "pipewire"), windows))]
    inner: Backend,
    /// Without capture support no value can exist, inside or outside the
    /// crate; `start` is the only constructor.
    #[cfg(not(any(all(target_os = "linux", feature = "pipewire"), windows)))]
    never: std::convert::Infallible,
}

impl ScreenCapture {
    /// Starts streaming. On Linux this opens the portal dialog and blocks
    /// until the user picks a source (or cancels); on Windows it starts on
    /// [`CaptureRequest::source_id`] right away.
    pub fn start(request: CaptureRequest) -> Result<Self, CaptureError> {
        #[cfg(any(all(target_os = "linux", feature = "pipewire"), windows))]
        {
            Ok(Self {
                inner: Backend::start(request)?,
            })
        }
        #[cfg(not(any(all(target_os = "linux", feature = "pipewire"), windows)))]
        {
            let _ = request;
            Err(CaptureError::Unsupported)
        }
    }

    pub fn info(&self) -> &CaptureInfo {
        #[cfg(any(all(target_os = "linux", feature = "pipewire"), windows))]
        {
            self.inner.info()
        }
        #[cfg(not(any(all(target_os = "linux", feature = "pipewire"), windows)))]
        {
            match self.never {}
        }
    }

    /// Waits up to `timeout` for the next frame.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<CapturedFrame, CaptureError> {
        #[cfg(any(all(target_os = "linux", feature = "pipewire"), windows))]
        {
            self.inner.recv_timeout(timeout)
        }
        #[cfg(not(any(all(target_os = "linux", feature = "pipewire"), windows)))]
        {
            let _ = timeout;
            match self.never {}
        }
    }

    /// Scales the following frames to `output`, for a preset change during
    /// the session; frames already queued keep their size. The portal
    /// session and the stream are not restarted.
    pub fn set_output(&self, output: OutputSize) {
        #[cfg(any(all(target_os = "linux", feature = "pipewire"), windows))]
        {
            self.inner.set_output(output)
        }
        #[cfg(not(any(all(target_os = "linux", feature = "pipewire"), windows)))]
        {
            let _ = output;
            match self.never {}
        }
    }

    /// Sends at most about `rate` frames a second (a little over it, so the
    /// host's pacer gets a new frame at each tick); `None`: every frame the
    /// source sends. Windows sends a frame for every screen update and every
    /// pointer move, far more than the stream uses, and converting them all
    /// costs CPU for nothing; the host sets its frame rate here. On Linux
    /// this does nothing: the compositor sends at the rate negotiated with
    /// PipeWire.
    pub fn set_max_rate(&self, rate: Option<crate::FrameRate>) {
        #[cfg(windows)]
        {
            self.inner.set_max_rate(rate)
        }
        #[cfg(all(target_os = "linux", feature = "pipewire"))]
        {
            let _ = rate;
        }
        #[cfg(not(any(all(target_os = "linux", feature = "pipewire"), windows)))]
        {
            let _ = rate;
            match self.never {}
        }
    }

    /// The session's live counters, for another thread (they outlive the
    /// session).
    pub fn counters(&self) -> std::sync::Arc<CaptureCounters> {
        #[cfg(any(all(target_os = "linux", feature = "pipewire"), windows))]
        {
            self.inner.counters()
        }
        #[cfg(not(any(all(target_os = "linux", feature = "pipewire"), windows)))]
        {
            match self.never {}
        }
    }

    /// Frames dropped because the consumer was too slow.
    pub fn dropped_frames(&self) -> u64 {
        #[cfg(any(all(target_os = "linux", feature = "pipewire"), windows))]
        {
            self.inner.dropped_frames()
        }
        #[cfg(not(any(all(target_os = "linux", feature = "pipewire"), windows)))]
        {
            match self.never {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: CaptureSource, name: &str) -> SourceEntry {
        SourceEntry {
            id: SourceId(0),
            kind,
            name: name.into(),
            model: None,
            size: None,
            primary: false,
            minimized: false,
        }
    }

    #[test]
    fn monitors_of_one_model_read_apart() {
        let monitor = |name: &str, model: Option<&str>| SourceEntry {
            model: model.map(Into::into),
            ..entry(CaptureSource::Monitor, name)
        };
        let mut list = [
            monitor(r"\\.\DISPLAY1", Some("AOC 24G2")),
            monitor(r"\\.\DISPLAY2", Some("AOC 24G2")),
            monitor(r"\\.\DISPLAY3", Some("Dell P2419H")),
            monitor(r"\\.\DISPLAY4", None),
        ];
        tell_models_apart(&mut list);
        let labels: Vec<&str> = list.iter().map(SourceEntry::label).collect();
        assert_eq!(
            labels,
            [
                "AOC 24G2 (1)",
                "AOC 24G2 (2)",
                "Dell P2419H",
                r"\\.\DISPLAY4"
            ]
        );
    }

    #[test]
    fn sources_are_picked_by_number_or_title() {
        let list = [
            entry(CaptureSource::Monitor, r"\\.\DISPLAY1"),
            entry(CaptureSource::Monitor, r"\\.\DISPLAY2"),
            entry(CaptureSource::Window, "Notes - Editor"),
            entry(CaptureSource::Window, "Notes"),
            entry(CaptureSource::Window, "Video Player"),
        ];
        assert_eq!(pick_source(&list, "2").unwrap().name, r"\\.\DISPLAY2");
        assert_eq!(pick_source(&list, " 5 ").unwrap().name, "Video Player");
        assert!(pick_source(&list, "0").is_err());
        assert!(pick_source(&list, "6").is_err());
        assert_eq!(pick_source(&list, "player").unwrap().name, "Video Player");
        // An exact title wins over titles that contain it.
        assert_eq!(pick_source(&list, "NOTES").unwrap().name, "Notes");
        let several = pick_source(&list, "e").unwrap_err();
        assert!(several.contains("3, 4, 5"), "{several}");
        // Monitors are picked by number only.
        assert!(pick_source(&list, "DISPLAY").is_err());
        assert!(pick_source(&list, "  ").is_err());
    }

    #[test]
    fn timestamps_start_at_zero_and_always_increase() {
        let mut clock = FrameClock::default();
        let t0 = Instant::now();
        assert_eq!(clock.stamp(t0), 0);
        assert_eq!(clock.stamp(t0 + Duration::from_micros(16_667)), 16_667);
        // Same instant twice, or a timestamp from the past: still increasing.
        assert_eq!(clock.stamp(t0 + Duration::from_micros(16_667)), 16_668);
        assert_eq!(clock.stamp(t0), 16_669);
        assert_eq!(clock.stamp(t0 + Duration::from_millis(50)), 50_000);
    }

    #[test]
    fn clocks_sharing_an_epoch_give_comparable_timestamps() {
        let epoch = MediaEpoch::now();
        let t = epoch.instant();
        let mut video = FrameClock::with_epoch(epoch);
        let mut audio = FrameClock::with_epoch(epoch);
        // Audio starts 10 ms in, video 12 ms in: the offset is kept.
        assert_eq!(audio.stamp(t + Duration::from_millis(10)), 10_000);
        assert_eq!(video.stamp(t + Duration::from_millis(12)), 12_000);
        assert_eq!(audio.stamp(t + Duration::from_millis(20)), 20_000);
        // Before the epoch: zero, then still strictly increasing.
        let mut early = FrameClock::with_epoch(MediaEpoch::at(t + Duration::from_secs(1)));
        assert_eq!(early.stamp(t), 0);
        assert_eq!(early.stamp(t), 1);
    }

    #[test]
    fn counters_add_up_and_the_longest_conversion_is_per_reading() {
        let c = CaptureCounters::new();
        assert_eq!(c.read(), CaptureStats::default());
        for ms in [4, 12, 7] {
            c.on_delivered();
            c.on_converted(Duration::from_millis(ms));
        }
        c.on_delivered();
        c.on_dropped();
        c.set_buffer_kind("MemFd");
        let n = Negotiated {
            framerate: (0, 1),
            max_framerate: (60, 1),
        };
        c.set_negotiated(n);
        let s = c.read();
        assert_eq!((s.delivered, s.converted, s.dropped), (4, 3, 1));
        assert_eq!(s.convert_total, Duration::from_millis(23));
        assert_eq!(s.convert_max, Duration::from_millis(12));
        assert_eq!((s.negotiated, s.buffer_kind), (Some(n), Some("MemFd")));
        // The longest starts again; totals do not.
        c.on_converted(Duration::from_millis(3));
        let s = c.read();
        assert_eq!(s.convert_max, Duration::from_millis(3));
        assert_eq!(s.convert_total, Duration::from_millis(26));
        assert_eq!(c.dropped(), 1);
    }

    #[test]
    fn output_size_follows_the_preset() {
        let src = Resolution::new(2560, 1600);
        assert_eq!(
            OutputSize::Preset(Preset::P1440, Alignment::Two).for_source(src),
            Ok(Resolution::new(2304, 1440))
        );
        assert_eq!(
            OutputSize::Native(Alignment::Two).for_source(Resolution::new(3840, 2160)),
            Ok(Resolution::new(2560, 1440))
        );
        assert!(OutputSize::Native(Alignment::Two)
            .for_source(Resolution::new(0, 10))
            .is_err());
    }

    #[cfg(not(any(all(target_os = "linux", feature = "pipewire"), windows)))]
    #[test]
    fn unsupported_builds_say_so() {
        let request =
            CaptureRequest::new(CaptureSource::Monitor, OutputSize::Native(Alignment::Two));
        assert!(matches!(
            ScreenCapture::start(request),
            Err(CaptureError::Unsupported)
        ));
    }
}
