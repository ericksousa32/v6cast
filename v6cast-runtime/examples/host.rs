//! Shares a monitor or a window with viewers over IPv6: capture -> encoder
//! -> host session. Linux (with the `pipewire` feature) and Windows.
//!
//! ```text
//! dev/build-manual-tests.sh
//! V6CAST_TOKEN='a long shared secret' target/manual/host --port 47600
//! V6CAST_TOKEN='a long shared secret' target/manual/host --window --preset 720p --fps 30
//! ```
//!
//! On Linux the portal dialog asks what to share. Windows has no such
//! dialog: the primary monitor is shared unless `--source` names another
//! monitor or a window, by its number in `--list-sources` or a part of the
//! window's title:
//!
//! ```text
//! host.exe --list-sources
//! host.exe --source 2
//! host.exe --source "firefox" --preset 720p
//! ```
//!
//! The program prints the address
//! viewers connect to (the stable global IPv6 address of the active
//! interface) and, every few seconds, each viewer's round trip, loss and the
//! bitrate sent. Commands on standard input, one per line:
//!
//! * `720p 30`, `1080p 60`, `1440p 60`, `native 30`: change the preset and
//!   frame rate for everyone (the bitrate goes back to automatic);
//! * `bitrate 15`: fix the bitrate at 15 Mbit/s; `bitrate auto`: let it adapt
//!   to the viewers' paths again (the default);
//! * `k`: send a keyframe now;
//! * `q` (or end of input): stop.
//!
//! When the encoder cannot keep up with the frame rate (openh264 at large
//! sizes), the host lowers the frame rate to 30 fps, then the preset one step
//! at a time, and says so; once the encoder has room again it raises them
//! back, a step at a time, up to the profile chosen (type a profile to choose
//! another). `--fixed-profile` keeps the profile chosen.
//!
//! Audio goes with the video, encoded with Opus: the whole system's audio
//! for a monitor; for a window, only its application's audio where that can
//! be taken (Windows 11; on Linux the application named with `--audio-app`),
//! else none unless `--system-audio` asks for the whole system's. `--no-audio`
//! sends none.
//!
//! The UDP port must be open in the firewall and the router (see
//! `docs/network-setup.md`).

#[path = "common/mod.rs"]
mod common;

use std::io::BufRead;
use std::net::{Ipv6Addr, SocketAddrV6};
use std::process::ExitCode;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use v6cast_media::audio::{window_identity, AudioCapture, AudioPlan, SilentReason, WindowIdentity};
use v6cast_media::capture::{
    list_sources, pick_source, CaptureCounters, CaptureError, CaptureInfo, CaptureRequest,
    CaptureSource, CaptureStats, MediaEpoch, ScreenCapture, SourceEntry, SourceId,
};
use v6cast_media::codec::{BackendPreference, H264Profile};
use v6cast_media::Backend;
use v6cast_net::discovery::{select_gua, system_snapshot};
use v6cast_protocol::{AudioConfig, AudioOff, FrameRate, Preset};
use v6cast_runtime::pacer::PacerStats;
use v6cast_runtime::source::output_for;
use v6cast_runtime::{
    AudioSetup, AutoEncoders, BitrateReason, EncodeTimes, HostAudioStats, HostConfig, HostEvent,
    HostSession, HostVideo, SessionSettings, SharedClock, SystemClock,
};

const DEFAULT_PORT: u16 = 47600;
/// How often the viewer table is printed.
const REPORT_EVERY: Duration = Duration::from_secs(5);

struct Args {
    port: u16,
    token: Option<String>,
    name: String,
    source: CaptureSource,
    /// `--source`: a number from `--list-sources` or a part of a window title.
    source_choice: Option<String>,
    list_sources: bool,
    preset: Preset,
    rate: FrameRate,
    encoder: BackendPreference,
    /// Fixed bitrate, bit/s; `None`: adaptive.
    bitrate: Option<u32>,
    baseline: bool,
    keyframe_interval: Option<Duration>,
    /// `--fixed-profile`: never change the preset or frame rate by itself.
    fixed_profile: bool,
    /// `--no-audio`: send no audio.
    no_audio: bool,
    /// `--graphics-capture`: a monitor through Windows Graphics Capture
    /// instead of Desktop Duplication.
    graphics_capture: bool,
    /// `--udp-buffer KB`: the UDP socket buffer to ask for (0: the system's).
    udp_buffer: Option<usize>,
    /// `--system-audio`: the whole system's audio, even for a window.
    system_audio: bool,
    /// `--audio-app`: the application whose audio goes with a window (Linux).
    audio_app: Option<String>,
}

const USAGE: &str = "usage: host [--port N] [--token T] [--name NAME] [--monitor|--window] \
    [--source NUMBER|TITLE] [--list-sources] [--preset 720p|1080p|1440p|native] [--fps 30|60] \
    [--software] [--bitrate MBIT] [--baseline] [--keyframe-interval SECONDS] [--fixed-profile] \
    [--no-audio|--system-audio|--audio-app NAME] [--graphics-capture] [--udp-buffer KB]\n\
    The group token can also come from V6CAST_TOKEN.\n\
    --list-sources (Windows) lists the monitors and windows; --source picks one by its number \
    or a part of a window's title (default: the primary monitor). On Linux the desktop's \
    sharing dialog asks instead.\n\
    --bitrate fixes the bitrate (Mbit/s); without it the bitrate adapts to the viewers.\n\
    --baseline codes H.264 Constrained Baseline instead of Main (CABAC) on a hardware encoder.\n\
    --keyframe-interval sets the periodic IDR (default 2 s, 1 to 10 s).\n\
    --fixed-profile keeps the preset and frame rate when the encoder cannot keep up; by \
    default the host lowers the frame rate, then the preset, one step at a time, and raises \
    them back once the encoder has room.\n\
    Audio: a monitor sends the whole system's audio; a window only its application's, where \
    it can be taken (Windows 11; on Linux name the application with --audio-app, e.g. \
    firefox), else none. --system-audio sends the whole system's audio for a window too; \
    --no-audio sends none.\n\
    --graphics-capture (Windows) captures a monitor with Windows Graphics Capture instead of \
    Desktop Duplication, to compare the two.\n\
    --udp-buffer sets the UDP socket buffers in KB (default 4096; 0 keeps the system's).\n\
    On Windows a hardware encoder runs with a 1 ms timer period (V6CAST_SYSTEM_TIMER=1 keeps \
    the system's, to compare); each report shows how long Sleep(1) lasts.";

/// `15` or `7.5`: Mbit/s, as bit/s.
fn mbit(text: &str) -> Result<u32, String> {
    let m: f64 = text
        .parse()
        .map_err(|_| format!("{text} is not a bitrate in Mbit/s"))?;
    if !(0.1..=200.0).contains(&m) {
        return Err(format!("{text} Mbit/s is out of 0.1..=200"));
    }
    Ok((m * 1e6) as u32)
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        port: DEFAULT_PORT,
        token: None,
        name: "v6cast host".into(),
        source: CaptureSource::Monitor,
        source_choice: None,
        list_sources: false,
        preset: Preset::P1080,
        rate: FrameRate::Fps60,
        encoder: BackendPreference::Auto,
        bitrate: None,
        baseline: false,
        keyframe_interval: None,
        fixed_profile: false,
        no_audio: false,
        graphics_capture: false,
        udp_buffer: None,
        system_audio: false,
        audio_app: None,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--port" => {
                args.port = value()?
                    .parse()
                    .map_err(|_| "--port needs a number from 1 to 65535".to_string())?
            }
            "--token" => args.token = Some(value()?),
            "--name" => args.name = value()?,
            "--window" => args.source = CaptureSource::Window,
            "--monitor" => args.source = CaptureSource::Monitor,
            "--source" => args.source_choice = Some(value()?),
            "--list-sources" => args.list_sources = true,
            "--preset" => args.preset = common::preset(&value()?)?,
            "--fps" => args.rate = common::rate(&value()?)?,
            "--software" => args.encoder = BackendPreference::SoftwareOnly,
            "--bitrate" => args.bitrate = Some(mbit(&value()?)?),
            "--baseline" => args.baseline = true,
            "--keyframe-interval" => {
                let secs: f64 = value()?
                    .parse()
                    .map_err(|_| "--keyframe-interval needs seconds".to_string())?;
                // Under 1 s (16 frames at 30 fps) VA-API refuses the period.
                if !(1.0..=10.0).contains(&secs) {
                    return Err("--keyframe-interval must be 1 to 10 seconds".into());
                }
                args.keyframe_interval = Some(Duration::from_secs_f64(secs));
            }
            "--fixed-profile" => args.fixed_profile = true,
            "--no-audio" => args.no_audio = true,
            "--graphics-capture" => args.graphics_capture = true,
            "--udp-buffer" => args.udp_buffer = Some(common::udp_buffer(&value()?)?),
            "--system-audio" => args.system_audio = true,
            "--audio-app" => args.audio_app = Some(value()?),
            "-h" | "--help" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    if args.port == 0 {
        return Err("--port must not be 0: viewers need a fixed port".into());
    }
    let audio_choices = [args.no_audio, args.system_audio, args.audio_app.is_some()];
    if audio_choices.into_iter().filter(|&c| c).count() > 1 {
        return Err("give one of --no-audio, --system-audio and --audio-app".into());
    }
    if args.audio_app.is_some() && !cfg!(target_os = "linux") {
        return Err(
            "--audio-app is for Linux; on Windows a shared window's application is found by itself"
                .into(),
        );
    }
    Ok(args)
}

/// What the operator typed.
enum Command {
    Profile(Preset, FrameRate),
    /// `None`: adaptive.
    Bitrate(Option<u32>),
    Keyframe,
    Quit,
}

const COMMANDS: &str =
    "commands: '1080p 60' (preset and fps), 'bitrate 15' or 'bitrate auto', 'k' keyframe, 'q' quit";

/// Reads commands from standard input on its own thread. Ctrl+C is `q`, so
/// the viewers are told the host stopped instead of waiting for a timeout.
fn read_commands() -> mpsc::Receiver<Command> {
    let (tx, rx) = mpsc::channel();
    let on_interrupt = tx.clone();
    if let Err(e) = ctrlc::set_handler(move || {
        let _ = on_interrupt.send(Command::Quit);
    }) {
        eprintln!("Ctrl+C will not stop cleanly ({e}); type 'q' instead");
    }
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let line = line.trim().trim_matches(['\'', '"']).trim();
            let command = match line {
                "" => continue,
                "q" | "quit" => Command::Quit,
                "k" => Command::Keyframe,
                "bitrate auto" => Command::Bitrate(None),
                other if other.starts_with("bitrate ") => match mbit(other[8..].trim()) {
                    Ok(bps) => Command::Bitrate(Some(bps)),
                    Err(e) => {
                        eprintln!("{e}; {COMMANDS}");
                        continue;
                    }
                },
                other => match common::profile(other) {
                    Ok((p, f)) => Command::Profile(p, f),
                    Err(e) => {
                        eprintln!("{e}; {COMMANDS}");
                        continue;
                    }
                },
            };
            if tx.send(command).is_err() {
                return;
            }
        }
        let _ = tx.send(Command::Quit);
    });
    rx
}

/// One line of `--list-sources`. Window titles stay on this terminal.
fn source_line(entry: &SourceEntry) -> String {
    let size = entry
        .size
        .map_or(String::new(), |s| format!(" {}x{}", s.width, s.height));
    let mut line = match &entry.model {
        Some(model) => format!("{model} ({}){size}", entry.name),
        None => format!("{}{size}", entry.name),
    };
    if entry.primary {
        line.push_str(" (primary)");
    }
    if entry.minimized {
        line.push_str(" (minimized: sends nothing until restored)");
    }
    line
}

fn print_sources() -> ExitCode {
    let list = match list_sources() {
        Ok(list) => list,
        Err(CaptureError::Unsupported) => {
            eprintln!(
                "--list-sources is for Windows; on Linux the desktop's sharing dialog lists them"
            );
            return ExitCode::from(2);
        }
        Err(e) => {
            eprintln!("cannot list the monitors and windows: {e}");
            return ExitCode::FAILURE;
        }
    };
    let mut kind = None;
    for (i, entry) in list.iter().enumerate() {
        if kind != Some(entry.kind) {
            kind = Some(entry.kind);
            println!(
                "{}",
                match entry.kind {
                    CaptureSource::Monitor => "monitors (no border on any Windows version):",
                    CaptureSource::Window =>
                        "windows (Windows 10 draws a yellow border around a captured window):",
                }
            );
        }
        println!("{:>4}  {}", i + 1, source_line(entry));
    }
    println!("share one with --source NUMBER, or --source \"part of a window title\"");
    ExitCode::SUCCESS
}

/// What `--source` names: the kind and id to capture.
fn chosen_source(args: &Args) -> Result<(CaptureSource, Option<SourceId>), String> {
    let Some(choice) = &args.source_choice else {
        if cfg!(windows) && args.source == CaptureSource::Window {
            return Err(
                "Windows has no dialog to pick a window: name it with --source (see --list-sources)"
                    .into(),
            );
        }
        return Ok((args.source, None));
    };
    let list = match list_sources() {
        Ok(list) => list,
        Err(CaptureError::Unsupported) => {
            return Err(
                "--source is for Windows; on Linux the desktop's sharing dialog asks".into(),
            )
        }
        Err(e) => return Err(format!("cannot list the monitors and windows: {e}")),
    };
    let entry = pick_source(&list, choice).map_err(|e| format!("{e} (see --list-sources)"))?;
    Ok((entry.kind, Some(entry.id)))
}

/// What is being shared, for the operator.
fn describe_capture(info: &CaptureInfo) -> String {
    let what = match info.source {
        CaptureSource::Monitor => "monitor",
        CaptureSource::Window => "window",
    };
    let mut line = format!("sharing a {what}");
    // A window's title can hold personal details and this output gets
    // shared: only a monitor's name is printed.
    if let (CaptureSource::Monitor, Some(name)) = (info.source, &info.name) {
        line.push_str(&format!(" ({name})"));
    }
    if let Some(size) = info.size {
        line.push_str(&format!(", {}x{}", size.width, size.height));
    }
    line.push_str(&format!(", via {}", info.method));
    if let Some(node) = info.node_id {
        line.push_str(&format!(" (node {node})"));
    }
    if info.border == Some(true) {
        line.push_str(
            "\n  Windows draws a yellow border around it (Windows 10 cannot capture a window without it)",
        );
    }
    if let Some(interval) = info.frame_interval {
        line.push_str(&format!(
            "\n  Windows leaves at least {:.1} ms between frames by default; now {:.1} ms",
            interval.default.as_secs_f64() * 1000.0,
            interval.now.as_secs_f64() * 1000.0
        ));
    }
    if let Some(reason) = &info.fallback_reason {
        line.push_str(&format!(
            "\n  Desktop Duplication could not capture this monitor: {reason}"
        ));
    }
    line
}

/// The audio sent with the capture, told to the operator. Application names
/// are not printed.
fn start_audio(
    args: &Args,
    source: CaptureSource,
    source_id: Option<SourceId>,
    epoch: MediaEpoch,
) -> AudioSetup {
    if args.no_audio {
        println!("audio: none (--no-audio)");
        return AudioSetup::Off(AudioOff::Disabled);
    }
    let capture = if args.system_audio {
        AudioCapture::start_system(epoch)
    } else {
        let window = source_id.and_then(window_identity).or_else(|| {
            args.audio_app.as_ref().map(|app| WindowIdentity {
                process_id: None,
                app_id: Some(app.clone()),
            })
        });
        AudioCapture::start_with_epoch(source, window.as_ref(), epoch)
    };
    match capture.plan() {
        AudioPlan::SystemLoopback => println!("audio: the whole system's audio"),
        AudioPlan::Application { nodes } => println!(
            "audio: the window's application ({} stream(s) playing now; streams it opens later are not taken)",
            nodes.len()
        ),
        AudioPlan::Process { .. } => {
            println!("audio: the window's application and its child processes")
        }
        AudioPlan::Silent(reason) => {
            println!("audio: none, {reason}");
            if let Some(hint) = audio_hint(reason, source) {
                println!("  {hint}");
            }
        }
    }
    AudioSetup::from_capture(capture)
}

/// What the operator can do about a silent capture.
fn audio_hint(reason: &SilentReason, source: CaptureSource) -> Option<&'static str> {
    let window = source == CaptureSource::Window;
    match reason {
        SilentReason::UnknownWindowOwner if cfg!(target_os = "linux") => Some(
            "name the window's application with --audio-app (e.g. firefox), or send the whole \
             system's audio with --system-audio",
        ),
        SilentReason::ApplicationIsQuiet => Some(
            "start the application's sound before the host (its streams are looked up once), \
             or send the whole system's audio with --system-audio",
        ),
        SilentReason::UnknownWindowOwner | SilentReason::NeedsNewerWindows if window => {
            Some("--system-audio sends the whole system's audio instead")
        }
        SilentReason::Unsupported if cfg!(target_os = "linux") => {
            Some("audio needs the pipewire feature (dev/build-manual-tests.sh builds it)")
        }
        _ => None,
    }
}

/// The address to give viewers, if this machine has a global IPv6 one.
fn public_address() -> Option<(Ipv6Addr, String)> {
    let snapshot = system_snapshot();
    select_gua(&snapshot, None).map(|c| (c.addr, c.interface_name.clone()))
}

fn print_address(port: u16) -> Option<Ipv6Addr> {
    match public_address() {
        Some((addr, interface)) => {
            println!("viewers connect to [{addr}]:{port} (on {interface})");
            Some(addr)
        }
        None => {
            println!("no global IPv6 address found; viewers on this machine can use [::1]:{port}");
            None
        }
    }
}

/// Counters at the last report, for rates.
struct Last {
    at: Instant,
    bytes: u64,
    frames: u64,
    pacer: PacerStats,
    capture: CaptureStats,
    audio: HostAudioStats,
    audio_bytes: u64,
    new_frames: EncodeTimes,
    repeats: EncodeTimes,
}

/// Average time per encode call since `before`: the whole call and, where the
/// encoder measures it, the upload (with the wait to map its texture), the
/// encoder itself and the hand-over between threads.
fn encode_line(what: &str, now: &EncodeTimes, before: &EncodeTimes) -> String {
    let calls = now.calls.saturating_sub(before.calls);
    if calls == 0 {
        return format!("{what} -");
    }
    let ms = |d: Duration, n: u64| d.as_secs_f64() * 1000.0 / n as f64;
    let total = ms(now.total.saturating_sub(before.total), calls);
    let measured = now.measured.saturating_sub(before.measured);
    if measured == 0 {
        return format!("{what} {total:.1} ms avg ({calls})");
    }
    let prepare = ms(now.prepare.saturating_sub(before.prepare), measured);
    let map = ms(now.map.saturating_sub(before.map), measured);
    let encode = ms(now.encode.saturating_sub(before.encode), measured);
    let handover = (total - prepare - encode).max(0.0);
    format!(
        "{what} {total:.1} ms avg ({calls}): upload {prepare:.1} (map wait {map:.1}), \
         encoder {encode:.1}, hand-over {handover:.1}"
    )
}

/// `60/1` as `60`, `30000/1001` as `29.97`, `0/1` as `any`.
fn fps_of((num, denom): (u32, u32)) -> String {
    if num == 0 || denom == 0 {
        return "any".into();
    }
    let f = f64::from(num) / f64::from(denom);
    if f.fract() == 0.0 {
        format!("{f:.0}")
    } else {
        format!("{f:.2}")
    }
}

fn print_viewers(
    host: &HostSession,
    counters: &CaptureCounters,
    method: &str,
    auto_profile: bool,
    last: &mut Last,
) {
    let stats = host.stats();
    let now = Instant::now();
    let secs = (now - last.at).as_secs_f64();
    let (bytes, frames) = (stats.broadcast.bytes, stats.broadcast.frames);
    let rate = common::mbits(bytes - last.bytes, secs);
    let fps = (frames - last.frames) as f64 / secs;
    let video = host.video_snapshot();
    let (p, q) = (video.pacer, last.pacer);
    let per_sec = |a: u64, b: u64| a.saturating_sub(b) as f64 / secs;
    // Every captured frame is either sent by a tick or replaced before one.
    let captured = per_sec(
        p.ticks - p.repeated + p.dropped_frames,
        q.ticks - q.repeated + q.dropped_frames,
    );
    let repeats = per_sec(p.repeated, q.repeated);
    let replaced = per_sec(p.dropped_frames, q.dropped_frames);
    let late = per_sec(p.skipped_ticks, q.skipped_ticks);
    let (c, d) = (counters.read(), last.capture);
    let delivered = per_sec(c.delivered, d.delivered);
    let converted_rate = per_sec(c.converted, d.converted);
    let converted = c.converted.saturating_sub(d.converted);
    let convert_avg = if converted > 0 {
        (c.convert_total.saturating_sub(d.convert_total)).as_secs_f64() * 1000.0 / converted as f64
    } else {
        0.0
    };
    let copy = if converted > 0 && c.copy_total > d.copy_total {
        format!(
            " (GPU copy {:.1} ms avg)",
            (c.copy_total - d.copy_total).as_secs_f64() * 1000.0 / converted as f64
        )
    } else {
        String::new()
    };
    let queue_drops = per_sec(c.dropped, d.dropped);
    let (a, b) = (host.audio_stats(), last.audio);
    let audio_bytes = stats.audio.bytes;
    let audio_line = matches!(host.audio_config(), AudioConfig::Opus(_)).then(|| {
        format!(
            "  audio: {:.0} packets/s sent, {:.0}/s silent and not sent, {:.0} kbit/s per viewer, \
             {} dropped on a full queue, {} encode errors",
            per_sec(a.packets, b.packets),
            per_sec(a.silent, b.silent),
            audio_bytes.saturating_sub(last.audio_bytes) as f64 * 8.0 / secs / 1000.0,
            a.queue_drops,
            a.encode_errors,
        )
    });
    let encode_text = format!(
        "encode: {}; {}{}",
        encode_line("new frames", &video.video.new_frames, &last.new_frames),
        encode_line("repeats", &video.video.repeats, &last.repeats),
        timer_text(),
    );
    *last = Last {
        new_frames: video.video.new_frames,
        repeats: video.video.repeats,
        at: now,
        bytes,
        frames,
        pacer: p,
        capture: c,
        audio: a,
        audio_bytes,
    };
    let mode = if host.fixed_bitrate().is_some() {
        "fixed"
    } else {
        "auto"
    };
    let encoder = stats.encoder.map_or("-".to_string(), |b| b.to_string());
    let target = host.stream_config().map(|c| common::fps(c.frame_rate));
    let target_text = target.map_or(String::new(), |t| format!(" of {t}"));
    let viewers = host.viewers();
    println!(
        "{} viewer(s), sending {fps:.0}{target_text} fps with {encoder}, {rate:.2} Mbit/s per viewer \
         (target {:.1}, {mode}), {} keyframes asked",
        viewers.len(),
        f64::from(video.bitrate_bps) / 1e6,
        stats.keyframes_asked
    );
    println!(
        "  capture {captured:.0} fps: {replaced:.0}/s replaced before sending, {repeats:.0}/s sent twice, \
         {late:.0}/s ticks late"
    );
    let negotiated = c.negotiated.map_or(String::new(), |n| {
        format!(
            ", negotiated {} fps, max {}",
            fps_of(n.framerate),
            fps_of(n.max_framerate)
        )
    });
    println!(
        "  {method}: {delivered:.0}/s delivered ({}{negotiated}), {converted_rate:.0}/s converted in \
         {convert_avg:.1} ms avg{copy}, {:.1} ms max, {queue_drops:.0}/s dropped on a full queue",
        c.buffer_kind.unwrap_or("-"),
        c.convert_max.as_secs_f64() * 1000.0,
    );
    println!("  {encode_text}");
    if let Some(line) = audio_line {
        println!("{line}");
    }
    if let Some(target) = target.filter(|&t| frames > 0 && fps < f64::from(t) * 0.9) {
        println!(
            "  the encoder does not keep up with {target} fps{}{}",
            if auto_profile {
                ""
            } else {
                ": try a smaller preset or 30 fps ('720p 30')"
            },
            if stats.encoder == Some(Backend::Software) {
                "; software encoding (openh264) is slow at large sizes, see \
                 docs/media-pipeline.md (Hardware encode on Fedora)"
            } else {
                ""
            }
        );
    }
    for v in viewers {
        let (loss, jitter) = v
            .telemetry
            .map_or((String::from("-"), String::from("-")), |t| {
                (
                    format!("{:.2}%", f64::from(t.loss_ppm) / 10_000.0),
                    format!("{:.1} ms", f64::from(t.jitter_us) / 1000.0),
                )
            });
        let skipped = v.sent.map_or(0, |s| s.frames_skipped);
        println!(
            "  {} {:<16} {:<45} rtt {:>6.1} ms  loss {loss:>6}  jitter {jitter:>8}  skipped {skipped}  idr asks {}",
            v.id,
            v.name,
            v.address,
            v.path.rtt.as_secs_f64() * 1000.0,
            v.keyframe_requests,
        );
    }
}

/// How long `Sleep(1)` lasts now (Windows), for the encode line.
#[cfg(windows)]
fn timer_text() -> String {
    let lasts = v6cast_media::mf::timer::sleep_1ms_lasts();
    format!("; Sleep(1) lasts {:.1} ms", lasts.as_secs_f64() * 1000.0)
}

#[cfg(not(windows))]
fn timer_text() -> String {
    String::new()
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    if args.list_sources {
        return print_sources();
    }
    let (source, source_id) = match chosen_source(&args) {
        Ok(chosen) => chosen,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let token = match common::token(args.token.clone()) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let mut config = HostConfig::new(args.port, token, args.name.clone());
    config.source = source;
    config.preset = args.preset;
    config.frame_rate = args.rate;
    config.encoder = args.encoder;
    if args.baseline {
        config.h264_profile = H264Profile::ConstrainedBaseline;
    }
    if let Some(interval) = args.keyframe_interval {
        config.keyframe_interval = interval;
    }
    config.auto_profile = !args.fixed_profile;
    if let Err(e) = config.validate() {
        eprintln!("{e}");
        return ExitCode::from(2);
    }

    let clock: SharedClock = Arc::new(SystemClock);
    let epoch = clock.epoch_now();
    let mut request = CaptureRequest::new(source, output_for(args.preset));
    request.epoch = Some(epoch);
    request.source_id = source_id;
    request.force_graphics_capture = args.graphics_capture;
    if cfg!(windows) {
        println!("Starting the capture ({source:?})...");
    } else {
        println!("Opening the screen sharing dialog ({source:?})...");
    }
    let capture = match ScreenCapture::start(request) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("capture failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    println!("{}", describe_capture(capture.info()));
    let audio = start_audio(&args, source, source_id, epoch);
    let method = capture.info().method;
    let counters = capture.counters();
    let video = HostVideo::new(
        &config,
        epoch,
        Box::new(AutoEncoders(args.encoder)),
        clock.now(),
    );
    let mut settings = SessionSettings::default();
    if let Some(bytes) = args.udp_buffer {
        settings.transport.socket_buffer = bytes;
    }
    let host = match HostSession::start_with_audio(
        &config,
        settings,
        video,
        Box::new(capture),
        clock,
        audio,
    ) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("cannot start the host session: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(bps) = args.bitrate {
        host.set_bitrate(Some(bps));
    }
    let bound: SocketAddrV6 = host.local_addr();
    println!("listening on UDP {bound}");
    println!("{}", common::buffers_line(host.socket_buffers()));
    let mut published = print_address(bound.port());
    println!("{COMMANDS}");

    let commands = read_commands();
    let mut last_report = Instant::now();
    let mut last = Last {
        at: Instant::now(),
        bytes: 0,
        frames: 0,
        pacer: PacerStats::default(),
        capture: CaptureStats::default(),
        audio: HostAudioStats::default(),
        audio_bytes: 0,
        new_frames: EncodeTimes::default(),
        repeats: EncodeTimes::default(),
    };
    let mut last_address_check = Instant::now();
    let failed = loop {
        match commands.try_recv() {
            Ok(Command::Quit) => break false,
            Ok(Command::Keyframe) => host.request_keyframe(),
            Ok(Command::Profile(p, f)) => {
                println!(
                    "switching to {} {} fps",
                    common::preset_name(p),
                    common::fps(f)
                );
                host.set_profile(p, f);
            }
            Ok(Command::Bitrate(bps)) => {
                match bps {
                    Some(b) => println!("bitrate fixed at {:.1} Mbit/s", f64::from(b) / 1e6),
                    None => println!("bitrate adapts to the viewers again"),
                }
                host.set_bitrate(bps);
            }
            Err(_) => {}
        }
        match host.events().recv_timeout(Duration::from_millis(100)) {
            Ok(HostEvent::ViewerJoined {
                viewer,
                name,
                address,
            }) => println!("{viewer} joined: {name} from {address}"),
            Ok(HostEvent::ViewerLeft { viewer, reason }) => println!("{viewer} left: {reason:?}"),
            Ok(HostEvent::StreamStarted(c)) => println!(
                "stream: {}x{} {} {} fps {:?}",
                c.width,
                c.height,
                common::preset_name(c.preset),
                common::fps(c.frame_rate),
                c.codec
            ),
            Ok(HostEvent::PresetRequested {
                viewer,
                preset,
                frame_rate,
            }) => println!(
                "{viewer} asks for {} {} fps (type '{} {}' to switch)",
                common::preset_name(preset),
                common::fps(frame_rate),
                common::preset_name(preset),
                common::fps(frame_rate),
            ),
            Ok(HostEvent::EncoderUnavailable { size, message }) => {
                eprintln!("no encoder for {size}: {message}")
            }
            Ok(HostEvent::BitrateChanged {
                bitrate_bps,
                reason,
            }) => println!(
                "bitrate -> {:.1} Mbit/s ({})",
                f64::from(bitrate_bps) / 1e6,
                match reason {
                    BitrateReason::Congestion => "loss or a growing round trip",
                    BitrateReason::Headroom => "the paths are clean",
                }
            ),
            Ok(HostEvent::ProfileLowered {
                from,
                to,
                encode_time,
                frame_period,
            }) => println!(
                "the encoder took {:.1} ms a frame, over the {:.1} ms of {} fps: lowered to {} {} fps \
                 (it comes back once the encoder has room; type '{} {}' to go back now, or start \
                 with --fixed-profile to keep the profile)",
                encode_time.as_secs_f64() * 1000.0,
                frame_period.as_secs_f64() * 1000.0,
                common::fps(from.1),
                common::preset_name(to.0),
                common::fps(to.1),
                common::preset_name(from.0),
                common::fps(from.1),
            ),
            Ok(HostEvent::ProfileRaised {
                to,
                encode_time,
                predicted,
                frame_period,
                ..
            }) => println!(
                "the encoder has room again ({:.1} ms a new frame, {:.1} ms predicted of {:.1} ms): \
                 raised to {} {} fps",
                encode_time.as_secs_f64() * 1000.0,
                predicted.as_secs_f64() * 1000.0,
                frame_period.as_secs_f64() * 1000.0,
                common::preset_name(to.0),
                common::fps(to.1),
            ),
            Ok(HostEvent::VideoEnded { error }) => {
                eprintln!(
                    "the capture ended: {}",
                    error.as_deref().unwrap_or("closed")
                );
                break true;
            }
            Err(_) => {}
        }
        if last_report.elapsed() >= REPORT_EVERY {
            last_report = Instant::now();
            print_viewers(&host, &counters, method, !args.fixed_profile, &mut last);
        }
        if last_address_check.elapsed() >= REPORT_EVERY {
            last_address_check = Instant::now();
            let now = public_address().map(|(a, _)| a);
            if now != published {
                println!("the global IPv6 address changed");
                published = print_address(bound.port());
            }
        }
    };
    println!("stopping...");
    match host.stop() {
        Ok(report) => println!(
            "done: {} viewers joined, {} frames sent, {} keyframes, {} audio packets",
            report.stats.viewers_joined,
            report.video.frames,
            report.video.keyframes,
            report.audio.packets
        ),
        Err(e) => {
            eprintln!("stop: {e}");
            return ExitCode::FAILURE;
        }
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
