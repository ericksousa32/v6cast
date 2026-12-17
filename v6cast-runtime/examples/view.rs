//! Watches a host's screen over IPv6 in a window (Linux and Windows): host
//! session -> decoder -> wgpu renderer.
//!
//! ```text
//! V6CAST_TOKEN='a long shared secret' view '[2001:db8::1]:47600'
//! V6CAST_TOKEN='a long shared secret' view 2001:db8::1 --name alice
//! ```
//!
//! The address is the one the `host` program prints; without a port, 47600.
//! Every few seconds the terminal also shows the pace: the interval between
//! pictures as they arrive and as they are shown (mean, spread, worst), and
//! the display's refresh rate. 60 fps on a 144 Hz display cannot be even.
//! The title bar shows the stream size, the frame rate shown, the round trip
//! time, the bitrate received and the decoder backend; the terminal prints
//! the same with the losses and keyframe requests every few seconds.
//!
//! `view --test-pattern` opens the window with a moving test pattern and no
//! network: it checks the window and the GPU on their own.
//!
//! Keys: `F11` or `F` full screen, `Esc` leaves full screen or quits, `1` to
//! `4` ask the host for 720p, 1080p, 1440p or native, `R` asks for the other
//! frame rate, `M` mutes or unmutes the audio. Only the host changes the
//! stream: it sees the request and decides.
//!
//! The host's audio plays on the default output device, 40 ms behind to
//! absorb the network's jitter (`--mute` starts muted, `--no-audio` does not
//! open the device). A host on this machine would capture that sound again
//! and send it back, an echo that grows: the viewer then starts muted.
//! The audio line also gives how far the sound lags the pictures, measured
//! on each new picture shown: the host stamps sound and pictures on one
//! clock, and the sound device says how long its samples take to be heard.
//! The display's own delay is not counted, so the real lag is about a
//! refresh or two less.

#[path = "common/mod.rs"]
mod common;

use std::net::{Ipv6Addr, SocketAddrV6};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use v6cast_media::codec::{open_decoder, probe, BackendPreference};
use v6cast_media::{Backend, Renderer, Resolution, YuvFrame};
use v6cast_net::addr::to_mapped;
use v6cast_net::discovery::system_snapshot;
use v6cast_net::GroupToken;
use v6cast_protocol::{FrameRate, Preset, StreamConfig};
use v6cast_runtime::{
    DeviceOutput, EndReason, Picture, ViewerConfig, ViewerEvent, ViewerSession, ViewerSettings,
    ViewerStats,
};
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Fullscreen, Window, WindowId};

const DEFAULT_PORT: u16 = 47600;
/// How often the title and the terminal line are refreshed.
const TITLE_EVERY: Duration = Duration::from_secs(1);
const PRINT_EVERY: Duration = Duration::from_secs(5);

struct Args {
    /// `None` for the test pattern.
    host: Option<SocketAddrV6>,
    token: Option<String>,
    name: String,
    decoder: BackendPreference,
    /// `--mute`: start with the audio muted.
    mute: bool,
    /// `--no-audio`: do not play the host's audio.
    no_audio: bool,
    /// `--udp-buffer KB`: the UDP socket buffer to ask for (0: the system's).
    udp_buffer: Option<usize>,
}

const USAGE: &str =
    "usage: view ADDRESS [--token T] [--name NAME] [--software] [--mute|--no-audio] \
    [--udp-buffer KB]\n\
    \x20      view --test-pattern\n\
    ADDRESS is '[2001:db8::1]:47600' or '2001:db8::1' (port 47600), or IPv4\n\
    (a VPN or a local network): '192.0.2.7:47600' or '192.0.2.7'.\n\
    The group token can also come from V6CAST_TOKEN.\n\
    --mute starts with the audio muted (M toggles it); --no-audio does not open the sound device.\n\
    --udp-buffer sets the UDP socket buffers in KB (default 4096; 0 keeps the system's).";

fn parse_address(text: &str) -> Result<SocketAddrV6, String> {
    if let Ok(addr) = text.parse::<std::net::SocketAddr>() {
        return Ok(to_mapped(addr));
    }
    let bare = text.trim_start_matches('[').trim_end_matches(']');
    bare.parse::<std::net::IpAddr>()
        .map(|ip| to_mapped(std::net::SocketAddr::new(ip, DEFAULT_PORT)))
        .map_err(|_| format!("{text} is not an IPv6 or IPv4 address (try '[2001:db8::1]:47600')"))
}

fn parse_args() -> Result<Args, String> {
    let default_name = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "viewer".into());
    let mut host = None;
    let mut test_pattern = false;
    let mut args = Args {
        host: None,
        token: None,
        name: default_name,
        decoder: BackendPreference::Auto,
        mute: false,
        no_audio: false,
        udp_buffer: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--token" => args.token = Some(value()?),
            "--name" => args.name = value()?,
            "--software" => args.decoder = BackendPreference::SoftwareOnly,
            "--test-pattern" => test_pattern = true,
            "--mute" => args.mute = true,
            "--no-audio" => args.no_audio = true,
            "--udp-buffer" => args.udp_buffer = Some(common::udp_buffer(&value()?)?),
            "-h" | "--help" => return Err(USAGE.into()),
            other if other.starts_with("--") => {
                return Err(format!("unknown argument {other}\n{USAGE}"))
            }
            other if host.is_none() => host = Some(parse_address(other)?),
            other => return Err(format!("one address only, not also {other}\n{USAGE}")),
        }
    }
    if test_pattern {
        if host.is_some() {
            return Err(format!("--test-pattern takes no address\n{USAGE}"));
        }
    } else {
        args.host = Some(host.ok_or_else(|| format!("give the host's address\n{USAGE}"))?);
    }
    Ok(args)
}

/// Sent to the event loop by the thread that waits for pictures.
enum Wake {
    Picture(Picture),
    /// Nothing new for a while: look at the session anyway.
    Tick,
}

struct Gpu {
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    renderer: Renderer,
}

impl Gpu {
    fn new(instance: &wgpu::Instance, window: Arc<Window>) -> Result<Self, String> {
        let size = window.inner_size();
        let surface = instance
            .create_surface(window)
            .map_err(|e| format!("cannot draw in the window: {e}"))?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .map_err(|e| format!("no GPU adapter for the window: {e}"))?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .map_err(|e| format!("cannot open the GPU: {e}"))?;
        let caps = surface.get_capabilities(&adapter);
        // The renderer writes gamma-encoded RGB: the target must not be sRGB.
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .or_else(|| caps.formats.first().copied())
            .ok_or("the window offers no surface format")?;
        if format.is_srgb() {
            eprintln!("warning: only sRGB surface formats; colours will look washed out");
        }
        // Mailbox shows the newest frame without waiting; Fifo is always there.
        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .ok_or("the window cannot be drawn on by this GPU")?;
        config.format = format;
        config.present_mode = present_mode;
        config.desired_maximum_frame_latency = 1;
        surface.configure(&device, &config);
        let info = adapter.get_info();
        println!(
            "drawing with {} ({:?}), {format:?}, {present_mode:?}",
            info.name, info.backend
        );
        Ok(Self {
            surface,
            config,
            renderer: Renderer::new(device, queue, format),
        })
    }

    fn resize(&mut self, size: PhysicalSize<u32>) {
        self.config.width = size.width.max(1);
        self.config.height = size.height.max(1);
        self.surface.configure(self.renderer.device(), &self.config);
    }

    /// Draws the last uploaded picture; `true` when it was presented.
    fn draw(&mut self) -> bool {
        let target = Resolution::new(self.config.width, self.config.height);
        let texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) => t,
            wgpu::CurrentSurfaceTexture::Suboptimal(t) => {
                // Drawn this time, configured again for the next.
                let view = t.texture.create_view(&Default::default());
                self.renderer.render(&view, target);
                self.renderer.queue().present(t);
                self.surface.configure(self.renderer.device(), &self.config);
                return true;
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(self.renderer.device(), &self.config);
                return false;
            }
            // Minimised, busy or a validation error: skip this frame.
            _ => return false,
        };
        let view = texture.texture.create_view(&Default::default());
        self.renderer.render(&view, target);
        self.renderer.queue().present(texture);
        true
    }
}

/// Decode times and frame sizes since the last [`Decodes::take`].
#[derive(Default)]
struct Decodes {
    count: u32,
    total: Duration,
    worst: Duration,
    /// The longest decode of a keyframe, which is much larger.
    worst_keyframe: Duration,
    bytes: u64,
    largest: usize,
}

impl Decodes {
    fn record(&mut self, picture: &Picture) {
        self.count += 1;
        self.total += picture.decode_time;
        self.worst = self.worst.max(picture.decode_time);
        if picture.keyframe {
            self.worst_keyframe = self.worst_keyframe.max(picture.decode_time);
        }
        self.bytes += picture.size_bytes as u64;
        self.largest = self.largest.max(picture.size_bytes);
    }

    fn take(&mut self) -> String {
        let d = std::mem::take(self);
        if d.count == 0 {
            return "decode -".into();
        }
        let ms = |t: Duration| t.as_secs_f64() * 1000.0;
        let keyframe = if d.worst_keyframe.is_zero() {
            String::new()
        } else {
            format!(", keyframe {:.1}", ms(d.worst_keyframe))
        };
        format!(
            "decode {:.1} ms avg, {:.1} max{keyframe}; frames {:.0} KB avg, {:.0} KB max",
            ms(d.total) / f64::from(d.count),
            ms(d.worst),
            d.bytes as f64 / f64::from(d.count) / 1024.0,
            d.largest as f64 / 1024.0
        )
    }
}

/// The most common frame shapes since the start, with how many of each gave
/// no picture in their own call: `frame shapes (held/all): 1x4 12n 40/900, ...`.
fn shapes_text(shapes: &std::collections::BTreeMap<String, v6cast_runtime::ShapeCount>) -> String {
    let mut list: Vec<_> = shapes.iter().collect();
    list.sort_by_key(|(_, c)| std::cmp::Reverse(c.frames));
    let parts: Vec<String> = list
        .iter()
        .take(6)
        .map(|(shape, c)| {
            let shape = if shape.is_empty() {
                "-"
            } else {
                shape.as_str()
            };
            format!("{shape} {}/{}", c.held, c.frames)
        })
        .collect();
    format!("frame shapes (held/all): {}", parts.join(", "))
}

/// How long `Sleep(1)` lasts now (Windows), for the decode line.
#[cfg(windows)]
fn timer_text() -> String {
    let lasts = v6cast_media::mf::timer::sleep_1ms_lasts();
    format!("; Sleep(1) lasts {:.1} ms", lasts.as_secs_f64() * 1000.0)
}

#[cfg(not(windows))]
fn timer_text() -> String {
    String::new()
}

/// Intervals between events since the last [`Pace::take`]: mean, spread
/// and worst. Even motion has the spread near zero.
#[derive(Default)]
struct Pace {
    last: Option<Instant>,
    count: u32,
    sum_ms: f64,
    sum_sq: f64,
    worst_ms: f64,
}

impl Pace {
    fn record(&mut self, at: Instant) {
        if let Some(prev) = self.last {
            let ms = at.saturating_duration_since(prev).as_secs_f64() * 1000.0;
            self.count += 1;
            self.sum_ms += ms;
            self.sum_sq += ms * ms;
            self.worst_ms = self.worst_ms.max(ms);
        }
        self.last = Some(at);
    }

    fn take(&mut self) -> String {
        if self.count == 0 {
            return "-".into();
        }
        let n = f64::from(self.count);
        let mean = self.sum_ms / n;
        let spread = (self.sum_sq / n - mean * mean).max(0.0).sqrt();
        let text = format!("{mean:.1} ms ±{spread:.1}, worst {:.1}", self.worst_ms);
        *self = Self {
            last: self.last,
            ..Self::default()
        };
        text
    }
}

/// How far the sound lags the pictures shown, sampled at each new picture.
#[derive(Default)]
struct Lag {
    count: u32,
    sum_ms: f64,
    sum_sq: f64,
    min_ms: f64,
    max_ms: f64,
}

impl Lag {
    fn record(&mut self, lag_us: i64) {
        let ms = lag_us as f64 / 1000.0;
        if self.count == 0 {
            (self.min_ms, self.max_ms) = (ms, ms);
        }
        self.count += 1;
        self.sum_ms += ms;
        self.sum_sq += ms * ms;
        self.min_ms = self.min_ms.min(ms);
        self.max_ms = self.max_ms.max(ms);
    }

    /// The lag since the last call (mean, spread, range), if measured.
    fn take(&mut self) -> Option<String> {
        if self.count == 0 {
            return None;
        }
        let n = f64::from(self.count);
        let mean = self.sum_ms / n;
        let spread = (self.sum_sq / n - mean * mean).max(0.0).sqrt();
        let text = format!(
            "{mean:+.0} ms ±{spread:.0} ({:+.0} to {:+.0})",
            self.min_ms, self.max_ms
        );
        *self = Self::default();
        Some(text)
    }
}

/// What the window shows about the stream.
#[derive(Default)]
struct Shown {
    size: Option<Resolution>,
    backend: Option<Backend>,
    /// Pictures drawn since the last title refresh.
    pictures: u32,
    /// Sum of receive-to-decoded times since the last refresh.
    decode: Duration,
    sized_window: bool,
}

struct App {
    viewer: Option<ViewerSession>,
    instance: wgpu::Instance,
    window: Option<Arc<Window>>,
    gpu: Option<Gpu>,
    shown: Shown,
    stream: Option<StreamConfig>,
    last_title: Instant,
    last_print: Instant,
    last_stats: (Instant, ViewerStats),
    /// When pictures arrived, and when new ones were shown.
    arrived: Pace,
    presented: Pace,
    decodes: Decodes,
    /// A picture was uploaded and not shown yet.
    fresh: bool,
    /// Host timestamp of the picture uploaded last.
    uploaded_us: Option<u64>,
    /// How far the sound lags the pictures shown.
    lag: Lag,
    /// The display's refresh rate, when the system says.
    display_hz: Option<f64>,
    ended: Option<EndReason>,
    error: Option<String>,
}

impl App {
    fn host_name(&self) -> String {
        self.viewer
            .as_ref()
            .map_or("test pattern".into(), |v| v.host_name().to_owned())
    }

    fn stats(&self) -> ViewerStats {
        self.viewer
            .as_ref()
            .map_or_else(ViewerStats::default, ViewerSession::stats)
    }

    fn on_picture(&mut self, picture: Picture) {
        let size = picture.frame.resolution();
        self.shown.size = Some(size);
        self.shown.backend = Some(picture.backend);
        self.shown.pictures += 1;
        self.shown.decode += picture
            .decoded_at
            .saturating_duration_since(picture.received_at);
        self.arrived.record(picture.received_at);
        self.decodes.record(&picture);
        self.fresh = true;
        self.uploaded_us = Some(picture.timestamp_us);
        if let Some(gpu) = &mut self.gpu {
            gpu.renderer.upload(&picture.frame);
        }
        if let Some(window) = &self.window {
            if !self.shown.sized_window {
                self.shown.sized_window = true;
                fit_window(window, size);
            }
            window.request_redraw();
        }
    }

    /// Looks at the session's events and refreshes the title.
    fn check_session(&mut self, event_loop: &ActiveEventLoop) {
        let events: Vec<ViewerEvent> = self
            .viewer
            .as_ref()
            .map(|v| v.events().try_iter().collect())
            .unwrap_or_default();
        for event in events {
            match event {
                ViewerEvent::StreamStarted(c) => {
                    println!(
                        "stream: {}x{} {} {} fps",
                        c.width,
                        c.height,
                        common::preset_name(c.preset),
                        common::fps(c.frame_rate)
                    );
                    self.stream = Some(c);
                }
                ViewerEvent::AudioAnnounced(c) => {
                    println!("audio: {}", common::audio_line(&c));
                }
                ViewerEvent::AudioStarted(backend) => {
                    let muted = self.viewer.as_ref().is_some_and(|v| v.audio_muted());
                    println!(
                        "audio plays through {backend}{}",
                        if muted {
                            ", muted (M unmutes)"
                        } else {
                            " (M mutes)"
                        }
                    );
                }
                ViewerEvent::AudioUnavailable(why) => {
                    println!("audio not played: {why}");
                }
                ViewerEvent::Audience(viewers) => {
                    println!("{viewers} watching");
                }
                ViewerEvent::Ended(reason) => {
                    println!("the session ended: {reason:?}");
                    self.ended = Some(reason);
                    event_loop.exit();
                    return;
                }
            }
        }
        if self.last_title.elapsed() >= TITLE_EVERY {
            self.refresh_title();
        }
        if self.last_print.elapsed() < PRINT_EVERY {
            return;
        }
        self.last_print = Instant::now();
        let display = self
            .display_hz
            .map_or("display rate unknown".to_string(), |hz| {
                format!("display {hz:.0} Hz")
            });
        println!(
            "pace: arrived {}, shown {}, {display}",
            self.arrived.take(),
            self.presented.take()
        );
        println!("  {}{}", self.decodes.take(), timer_text());
        if let Some(viewer) = &self.viewer {
            let s = viewer.stats();
            println!(
                "rtt {:.1} ms, {} frames, {} gaps, {} keyframe requests, {} decode errors, {} replaced",
                s.rtt.as_secs_f64() * 1000.0,
                s.frames,
                s.gate.gaps,
                s.keyframe_requests,
                s.decode.errors,
                viewer.pictures().replaced(),
            );
            println!(
                "decoder: {} frames in, {} pictures out, {} without a picture, {} skipped; \
                 {} queue drops",
                s.decode.frames,
                s.decode.pictures,
                s.decode.pending,
                s.decode.skipped,
                s.queue_drops,
            );
            if s.decode.pending > 0 {
                println!("  {}", shapes_text(&s.decode.shapes));
            }
            let a = s.audio;
            if a.packets > 0 {
                println!(
                    "audio: {} played, {} concealed, {} skipped, {} late, {} rebuffers, \
                     {} ms buffered, rate {:+} ppm{}",
                    a.played,
                    a.concealed,
                    a.skipped,
                    a.late,
                    a.rebuffers,
                    a.level_ms,
                    a.rate_ppm,
                    if s.audio_muted { ", muted" } else { "" }
                );
            }
            if let Some(lag) = self.lag.take() {
                println!("  sound after picture: {lag}, display delay not counted");
            }
        }
    }

    /// Compares the sound heard now with the picture just shown.
    fn measure_lag(&mut self, shown_at: Instant) {
        let heard = self.viewer.as_ref().and_then(ViewerSession::audio_heard);
        if let (Some(heard), Some(picture_us)) = (heard, self.uploaded_us) {
            self.lag.record(heard.lag_us(picture_us, shown_at));
        }
    }

    fn refresh_title(&mut self) {
        let now = Instant::now();
        let elapsed = (now - self.last_title).as_secs_f64();
        self.last_title = now;
        let stats = self.stats();
        let rate = common::mbits(
            stats.bytes - self.last_stats.1.bytes,
            (now - self.last_stats.0).as_secs_f64(),
        );
        self.last_stats = (now, stats.clone());
        let next = Shown {
            size: self.shown.size,
            backend: self.shown.backend,
            sized_window: self.shown.sized_window,
            ..Shown::default()
        };
        let shown = std::mem::replace(&mut self.shown, next);
        let fps = f64::from(shown.pictures) / elapsed;
        let decode_ms = if shown.pictures > 0 {
            shown.decode.as_secs_f64() * 1000.0 / f64::from(shown.pictures)
        } else {
            0.0
        };
        let size = shown
            .size
            .map_or("waiting for a picture".to_string(), |s| s.to_string());
        let backend = shown.backend.map_or("-".to_string(), |b| b.to_string());
        let title = format!(
            "v6cast - {} - {size} - {fps:.0} fps - rtt {:.0} ms - {rate:.1} Mbit/s - decode {decode_ms:.1} ms ({backend})",
            self.host_name(),
            stats.rtt.as_secs_f64() * 1000.0,
        );
        if let Some(window) = &self.window {
            window.set_title(&title);
        }
    }

    fn on_key(&mut self, event_loop: &ActiveEventLoop, key: &Key) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let current_rate = self.stream.map_or(FrameRate::Fps60, |c| c.frame_rate);
        let current_preset = self.stream.map_or(Preset::P1080, |c| c.preset);
        let ask = |preset: Preset, rate: FrameRate| {
            println!(
                "asking the host for {} {} fps",
                common::preset_name(preset),
                common::fps(rate)
            );
            match &self.viewer {
                Some(viewer) => viewer.request_preset(preset, rate),
                None => println!("(test pattern: no host to ask)"),
            }
        };
        match key {
            Key::Named(NamedKey::F11) => toggle_fullscreen(&window),
            Key::Named(NamedKey::Escape) => {
                if window.fullscreen().is_some() {
                    window.set_fullscreen(None);
                } else {
                    event_loop.exit();
                }
            }
            Key::Character(c) => match c.to_lowercase().as_str() {
                "f" => toggle_fullscreen(&window),
                "m" => match &self.viewer {
                    Some(viewer) => {
                        let muted = !viewer.audio_muted();
                        viewer.set_audio_muted(muted);
                        println!("{}", if muted { "audio muted" } else { "audio on" });
                    }
                    None => println!("(test pattern: no audio)"),
                },
                "1" => ask(Preset::P720, current_rate),
                "2" => ask(Preset::P1080, current_rate),
                "3" => ask(Preset::P1440, current_rate),
                "4" => ask(Preset::Native, current_rate),
                "r" => {
                    let other = match current_rate {
                        FrameRate::Fps30 => FrameRate::Fps60,
                        FrameRate::Fps60 => FrameRate::Fps30,
                    };
                    ask(current_preset, other);
                }
                _ => {}
            },
            _ => {}
        }
    }
}

fn toggle_fullscreen(window: &Window) {
    if window.fullscreen().is_some() {
        window.set_fullscreen(None);
    } else {
        window.set_fullscreen(Some(Fullscreen::Borderless(None)));
    }
}

/// Sizes the window to the stream, scaled down to fit 90% of the monitor.
fn fit_window(window: &Window, stream: Resolution) {
    if window.fullscreen().is_some() {
        return;
    }
    let (mut w, mut h) = (f64::from(stream.width), f64::from(stream.height));
    if let Some(monitor) = window.current_monitor() {
        let m = monitor.size();
        let scale = (f64::from(m.width) * 0.9 / w)
            .min(f64::from(m.height) * 0.9 / h)
            .min(1.0);
        w *= scale;
        h *= scale;
    }
    let _ = window.request_inner_size(PhysicalSize::new(w as u32, h as u32));
}

impl ApplicationHandler<Wake> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attributes = Window::default_attributes()
            .with_title(format!("v6cast - {}", self.host_name()))
            .with_inner_size(PhysicalSize::new(1280, 720));
        let window = match event_loop.create_window(attributes) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                self.error = Some(format!("cannot open a window: {e}"));
                event_loop.exit();
                return;
            }
        };
        match Gpu::new(&self.instance, Arc::clone(&window)) {
            Ok(gpu) => self.gpu = Some(gpu),
            Err(e) => {
                self.error = Some(e);
                event_loop.exit();
                return;
            }
        }
        window.request_redraw();
        self.display_hz = window
            .current_monitor()
            .and_then(|m| m.refresh_rate_millihertz())
            .map(|mhz| f64::from(mhz) / 1000.0);
        if let Some(hz) = self.display_hz {
            println!("display: {hz:.0} Hz");
        }
        self.window = Some(window);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, wake: Wake) {
        if let Wake::Picture(picture) = wake {
            self.on_picture(picture);
        }
        self.check_session(event_loop);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let Some(gpu) = &mut self.gpu {
                    gpu.resize(size);
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                let presented = self.gpu.as_mut().is_some_and(Gpu::draw);
                if presented && std::mem::take(&mut self.fresh) {
                    let now = Instant::now();
                    self.presented.record(now);
                    self.measure_lag(now);
                }
            }
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        logical_key,
                        state: ElementState::Pressed,
                        repeat: false,
                        ..
                    },
                ..
            } => self.on_key(event_loop, &logical_key),
            _ => {}
        }
    }
}

/// Hands every new picture to the event loop, and wakes it now and then so
/// it sees the session end even when no picture comes.
fn forward_pictures(viewer: &ViewerSession, proxy: EventLoopProxy<Wake>) {
    let pictures = Arc::clone(viewer.pictures());
    std::thread::Builder::new()
        .name("v6cast-view-pictures".into())
        .spawn(move || loop {
            let wake = match pictures.wait_timeout(Duration::from_millis(250)) {
                Some(picture) => Wake::Picture(picture),
                None if pictures.is_closed() => return,
                None => Wake::Tick,
            };
            if proxy.send_event(wake).is_err() {
                return;
            }
        })
        .expect("cannot start a thread");
}

/// Which decoder the stream will get, for the terminal. The title bar then
/// shows the one in use (it changes to software if the hardware one fails).
fn decoder_plan(preference: BackendPreference) -> String {
    if preference == BackendPreference::SoftwareOnly {
        return "decoder: software (openh264), as asked".into();
    }
    match probe()
        .into_iter()
        .find(|c| c.decode && c.backend != Backend::Software)
    {
        Some(c) => format!(
            "decoder: {}{} for streams of {} and larger; software (openh264) below that or if it fails",
            c.backend,
            c.device.map_or(String::new(), |d| format!(" ({d})")),
            c.min_resolution.unwrap_or(Resolution::new(1, 1))
        ),
        None => "decoder: software (openh264), no hardware decoder on this machine".into(),
    }
}

/// Connects to `host`; on failure, says why and returns the exit code.
fn connect(host: SocketAddrV6, token: GroupToken, args: &Args) -> Result<ViewerSession, ExitCode> {
    let config = ViewerConfig::new(host, token, args.name.clone());
    let decoder = open_decoder(args.decoder).map_err(|e| {
        eprintln!("no H.264 decoder: {e}");
        ExitCode::FAILURE
    })?;
    println!("{}", decoder_plan(args.decoder));
    let mut settings = ViewerSettings {
        start_muted: args.mute,
        ..ViewerSettings::default()
    };
    if let Some(bytes) = args.udp_buffer {
        settings.transport.socket_buffer = bytes;
    }
    if !args.no_audio && !args.mute && on_this_machine(*host.ip()) {
        settings.start_muted = true;
        println!(
            "the host is on this machine: its audio capture would take this viewer's sound and \
             send it back (an echo that grows), so the audio starts muted; M unmutes it \
             (with headphones, or when the host shares a window's audio)"
        );
    }
    println!("connecting to {host} as {}...", args.name);
    let connected = if args.no_audio {
        ViewerSession::connect(&config, settings, Box::new(decoder))
    } else {
        ViewerSession::connect_with_audio(
            &config,
            settings,
            Box::new(decoder),
            Box::new(DeviceOutput),
        )
    };
    let viewer = connected.map_err(|e| {
        eprintln!("cannot connect to {host}: {e}");
        eprintln!(
            "check the address, the token, and that the host's firewall and router let UDP {} in",
            host.port()
        );
        ExitCode::FAILURE
    })?;
    println!("connected to {}", viewer.host_name());
    println!("{}", common::buffers_line(viewer.socket_buffers()));
    Ok(viewer)
}

/// Whether `ip` is this machine: the loopback or one of its own addresses.
fn on_this_machine(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return v4.is_loopback() || v6cast_net::discovery::local_ipv4().contains(&v4);
    }
    ip.is_loopback() || system_snapshot().candidates.iter().any(|c| c.addr == ip)
}

/// Sends a moving 1280x720 test pattern at 30 fps, for `--test-pattern`.
fn test_pattern(proxy: EventLoopProxy<Wake>) {
    std::thread::Builder::new()
        .name("v6cast-view-pattern".into())
        .spawn(move || {
            let size = Resolution::new(1280, 720);
            let (w, h) = (size.width as usize, size.height as usize);
            let started = Instant::now();
            for n in 0u32.. {
                let mut frame = YuvFrame::black(size).expect("a valid size");
                let (y, u, v) = frame.planes_mut();
                // A white bar that sweeps over a grey ramp, and colour bands
                // that slide.
                let bar = (n as usize * 8) % w;
                for row in 0..h {
                    for col in 0..w {
                        y[row * w + col] = if col.abs_diff(bar) < 12 {
                            235
                        } else {
                            60 + (row * 100 / h) as u8
                        };
                    }
                }
                for row in 0..h / 2 {
                    for col in 0..w / 2 {
                        let band = ((col + n as usize * 2) / 80) % 4;
                        u[row * w / 2 + col] = [90, 166, 128, 200][band];
                        v[row * w / 2 + col] = [200, 90, 128, 166][band];
                    }
                }
                let now = Instant::now();
                let picture = Picture {
                    frame,
                    frame_id: n,
                    keyframe: n % 60 == 0,
                    timestamp_us: u64::from(n) * 33_333,
                    received_at: now,
                    decoded_at: now,
                    decode_time: Duration::ZERO,
                    size_bytes: 0,
                    backend: Backend::Software,
                };
                if proxy.send_event(Wake::Picture(picture)).is_err() {
                    return;
                }
                let next = started + Duration::from_micros(u64::from(n + 1) * 33_333);
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        })
        .expect("cannot start a thread");
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let token = match args
        .host
        .map(|_| common::token(args.token.clone()))
        .transpose()
    {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let viewer = match (args.host, token) {
        (Some(host), Some(token)) => match connect(host, token, &args) {
            Ok(v) => Some(v),
            Err(code) => return code,
        },
        _ => None,
    };

    let event_loop = match EventLoop::<Wake>::with_user_event().build() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot start the window system: {e}");
            return ExitCode::FAILURE;
        }
    };
    event_loop.set_control_flow(ControlFlow::Wait);
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_with_display_handle_from_env(
        Box::new(event_loop.owned_display_handle()),
    ));
    match &viewer {
        Some(viewer) => forward_pictures(viewer, event_loop.create_proxy()),
        None => test_pattern(event_loop.create_proxy()),
    }
    let now = Instant::now();
    let mut app = App {
        last_stats: (now, ViewerStats::default()),
        viewer,
        instance,
        window: None,
        gpu: None,
        shown: Shown::default(),
        stream: None,
        last_title: now,
        last_print: now,
        arrived: Pace::default(),
        presented: Pace::default(),
        decodes: Decodes::default(),
        fresh: false,
        uploaded_us: None,
        lag: Lag::default(),
        display_hz: None,
        ended: None,
        error: None,
    };
    let run = event_loop.run_app(&mut app);
    // The window goes before the session, so the picture thread sees the
    // pictures close and ends.
    app.gpu = None;
    app.window = None;
    if let Some(viewer) = app.viewer.take() {
        match viewer.stop() {
            Ok(report) => println!(
                "done: {} frames, {} pictures, {} gaps, {} keyframe requests, {} decode errors",
                report.stats.frames,
                report.stats.decode.pictures,
                report.stats.gate.gaps,
                report.stats.keyframe_requests,
                report.stats.decode.errors
            ),
            Err(e) => eprintln!("stop: {e}"),
        }
    }
    if let Err(e) = run {
        eprintln!("the window system failed: {e}");
        return ExitCode::FAILURE;
    }
    if let Some(e) = app.error {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    match app.ended {
        None | Some(EndReason::Stopped) | Some(EndReason::HostClosed) => ExitCode::SUCCESS,
        Some(_) => ExitCode::FAILURE,
    }
}
