//! Shares a monitor or a window with viewers over IPv6 (Linux, `pipewire`
//! feature): portal capture -> encoder -> host session.
//!
//! ```text
//! dev/build-manual-tests.sh
//! V6CAST_TOKEN='a long shared secret' target/manual/host --port 47600
//! V6CAST_TOKEN='a long shared secret' target/manual/host --window --preset 720p --fps 30
//! ```
//!
//! The portal dialog asks what to share. The program prints the address
//! viewers connect to (the stable global IPv6 address of the active
//! interface) and, every few seconds, each viewer's round trip, loss and the
//! bitrate sent. Commands on standard input, one per line:
//!
//! * `720p 30`, `1080p 60`, `1440p 60`, `native 30`: change the preset and
//!   frame rate for everyone;
//! * `k`: send a keyframe now;
//! * `q` (or end of input): stop.
//!
//! The UDP port must be open in the firewall and the router (see the
//! README, Network setup).

#[path = "common/mod.rs"]
mod common;

use std::io::BufRead;
use std::net::{Ipv6Addr, SocketAddrV6};
use std::process::ExitCode;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use v6cast_media::capture::{CaptureRequest, CaptureSource, ScreenCapture};
use v6cast_media::codec::BackendPreference;
use v6cast_media::Backend;
use v6cast_net::discovery::{select_gua, system_snapshot};
use v6cast_protocol::{FrameRate, Preset};
use v6cast_runtime::source::output_for;
use v6cast_runtime::{
    AutoEncoders, HostConfig, HostEvent, HostSession, HostVideo, SessionSettings, SharedClock,
    SystemClock,
};

const DEFAULT_PORT: u16 = 47600;
/// How often the viewer table is printed.
const REPORT_EVERY: Duration = Duration::from_secs(5);

struct Args {
    port: u16,
    token: Option<String>,
    name: String,
    source: CaptureSource,
    preset: Preset,
    rate: FrameRate,
    encoder: BackendPreference,
}

const USAGE: &str = "usage: host [--port N] [--token T] [--name NAME] [--monitor|--window] \
    [--preset 720p|1080p|1440p|native] [--fps 30|60] [--software]\n\
    The group token can also come from V6CAST_TOKEN.";

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        port: DEFAULT_PORT,
        token: None,
        name: "v6cast host".into(),
        source: CaptureSource::Monitor,
        preset: Preset::P1080,
        rate: FrameRate::Fps60,
        encoder: BackendPreference::Auto,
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
            "--preset" => args.preset = common::preset(&value()?)?,
            "--fps" => args.rate = common::rate(&value()?)?,
            "--software" => args.encoder = BackendPreference::SoftwareOnly,
            "-h" | "--help" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    if args.port == 0 {
        return Err("--port must not be 0: viewers need a fixed port".into());
    }
    Ok(args)
}

/// What the operator typed.
enum Command {
    Profile(Preset, FrameRate),
    Keyframe,
    Quit,
}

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
                other => match common::profile(other) {
                    Ok((p, f)) => Command::Profile(p, f),
                    Err(e) => {
                        eprintln!("{e}; commands: '1080p 60', 'k', 'q'");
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
}

fn print_viewers(host: &HostSession, last: &mut Last) {
    let stats = host.stats();
    let now = Instant::now();
    let secs = (now - last.at).as_secs_f64();
    let (bytes, frames) = (stats.broadcast.bytes, stats.broadcast.frames);
    let rate = common::mbits(bytes - last.bytes, secs);
    let fps = (frames - last.frames) as f64 / secs;
    *last = Last {
        at: now,
        bytes,
        frames,
    };
    let encoder = stats.encoder.map_or("-".to_string(), |b| b.to_string());
    let target = host.stream_config().map(|c| common::fps(c.frame_rate));
    let target_text = target.map_or(String::new(), |t| format!(" of {t}"));
    let viewers = host.viewers();
    println!(
        "{} viewer(s), sending {fps:.0}{target_text} fps with {encoder}, {rate:.2} Mbit/s per viewer, {} keyframes asked",
        viewers.len(),
        stats.keyframes_asked
    );
    if let Some(target) = target.filter(|&t| frames > 0 && fps < f64::from(t) * 0.9) {
        println!(
            "  the encoder does not keep up with {target} fps: try a smaller preset or 30 fps \
             ('720p 30'){}",
            if stats.encoder == Some(Backend::Software) {
                "; software encoding (openh264) is slow at large sizes, see the README \
                 (Hardware encode on Fedora)"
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

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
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
    config.source = args.source;
    config.preset = args.preset;
    config.frame_rate = args.rate;
    config.encoder = args.encoder;
    if let Err(e) = config.validate() {
        eprintln!("{e}");
        return ExitCode::from(2);
    }

    let clock: SharedClock = Arc::new(SystemClock);
    let epoch = clock.epoch_now();
    let mut request = CaptureRequest::new(args.source, output_for(args.preset));
    request.epoch = Some(epoch);
    println!("Opening the screen sharing dialog ({:?})...", args.source);
    let capture = match ScreenCapture::start(request) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("capture failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    println!("sharing: {:?}", capture.info());
    let video = HostVideo::new(
        &config,
        epoch,
        Box::new(AutoEncoders(args.encoder)),
        clock.now(),
    );
    let host = match HostSession::start(
        &config,
        SessionSettings::default(),
        video,
        Box::new(capture),
        clock,
    ) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("cannot start the host session: {e}");
            return ExitCode::FAILURE;
        }
    };
    let bound: SocketAddrV6 = host.local_addr();
    println!("listening on UDP {bound}");
    let mut published = print_address(bound.port());
    println!("commands: '720p 30' / '1080p 60' / '1440p 60' / 'native 30', 'k' keyframe, 'q' quit");

    let commands = read_commands();
    let mut last_report = Instant::now();
    let mut last = Last {
        at: Instant::now(),
        bytes: 0,
        frames: 0,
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
            print_viewers(&host, &mut last);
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
            "done: {} viewers joined, {} frames sent, {} keyframes",
            report.stats.viewers_joined, report.video.frames, report.video.keyframes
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
