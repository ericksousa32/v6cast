//! Manual test of the host video pipeline with real capture (Linux,
//! `pipewire` feature): portal capture -> pacer -> encoder, on the system
//! clock, as the host will run it. No network.
//!
//! Build it in the container and run it on the host:
//!
//! ```text
//! dev/build-manual-tests.sh
//! target/manual/host_pipeline                         # monitor, 1080p60, 10 s
//! target/manual/host_pipeline --window --seconds 20 --switch 720p:30
//! ```
//!
//! The portal dialog asks what to share. The program writes the stream to
//! `--out` (default `v6cast-host/host.h264`, playable with `mpv`) and prints,
//! every second, the frames sent, how many were repeats of a still screen,
//! the keyframes and the backend. With `--switch PRESET:FPS` it changes the
//! preset and frame rate half way through. What to check: on a still window
//! the frame rate stays at the target (repeats instead of 0.5 fps), a
//! keyframe arrives every 2 s, and the switch gives a new stream line.

use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use v6cast_media::capture::{CaptureRequest, CaptureSource, ScreenCapture};
use v6cast_media::codec::BackendPreference;
use v6cast_media::{FrameRate, Preset};
use v6cast_net::GroupToken;
use v6cast_runtime::source::output_for;
use v6cast_runtime::{
    AutoEncoders, HostConfig, HostVideo, HostVideoThread, SharedClock, SystemClock, VideoCommand,
    VideoEvent,
};

struct Args {
    source: CaptureSource,
    preset: Preset,
    rate: FrameRate,
    seconds: u64,
    switch: Option<(Preset, FrameRate)>,
    out: PathBuf,
    encoder: BackendPreference,
}

fn preset(name: &str) -> Result<Preset, String> {
    match name {
        "720p" => Ok(Preset::P720),
        "1080p" => Ok(Preset::P1080),
        "1440p" => Ok(Preset::P1440),
        "native" => Ok(Preset::Native),
        other => Err(format!("unknown preset {other}")),
    }
}

fn rate(fps: &str) -> Result<FrameRate, String> {
    match fps {
        "30" => Ok(FrameRate::Fps30),
        "60" => Ok(FrameRate::Fps60),
        other => Err(format!("fps must be 30 or 60, not {other}")),
    }
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        source: CaptureSource::Monitor,
        preset: Preset::P1080,
        rate: FrameRate::Fps60,
        seconds: 10,
        switch: None,
        out: PathBuf::from("v6cast-host"),
        encoder: BackendPreference::Auto,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = || it.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--window" => args.source = CaptureSource::Window,
            "--monitor" => args.source = CaptureSource::Monitor,
            "--software" => args.encoder = BackendPreference::SoftwareOnly,
            "--preset" => args.preset = preset(&value()?)?,
            "--fps" => args.rate = rate(&value()?)?,
            "--seconds" => {
                args.seconds = value()?
                    .parse()
                    .map_err(|_| "--seconds needs a number".to_string())?
            }
            "--switch" => {
                let v = value()?;
                let (p, f) = v.split_once(':').ok_or("--switch takes PRESET:FPS")?;
                args.switch = Some((preset(p)?, rate(f)?));
            }
            "--out" => args.out = PathBuf::from(value()?),
            "-h" | "--help" => {
                return Err("usage: host_pipeline [--monitor|--window] \
                    [--preset 720p|1080p|1440p|native] [--fps 30|60] [--seconds N] \
                    [--switch PRESET:FPS] [--software] [--out DIR]"
                    .into())
            }
            other => return Err(format!("unknown argument {other} (try --help)")),
        }
    }
    Ok(args)
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    if let Err(e) = std::fs::create_dir_all(&args.out) {
        eprintln!("cannot create {}: {e}", args.out.display());
        return ExitCode::FAILURE;
    }
    let path = args.out.join("host.h264");
    let mut file = match File::create(&path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("cannot create {}: {e}", path.display());
            return ExitCode::FAILURE;
        }
    };

    let clock: SharedClock = Arc::new(SystemClock);
    // A local test needs no secret: the token is only checked by a network
    // session, which this program does not open.
    let token = GroupToken::new([0u8; 16]).expect("a 16-byte token");
    let mut config = HostConfig::new(0, token, "host_pipeline");
    config.source = args.source;
    config.preset = args.preset;
    config.frame_rate = args.rate;
    config.encoder = args.encoder;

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
    println!("granted: {:?}", capture.info());
    // Ticks start now, after the dialog, on the epoch's timeline.
    let video = HostVideo::new(
        &config,
        epoch,
        Box::new(AutoEncoders(args.encoder)),
        clock.now(),
    );
    let thread = match HostVideoThread::spawn(video, Box::new(capture), Arc::clone(&clock)) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("cannot start the pipeline: {e}");
            return ExitCode::FAILURE;
        }
    };

    let started = Instant::now();
    let end = started + Duration::from_secs(args.seconds);
    let mut switched = args.switch.is_none();
    let (mut frames, mut repeats, mut keyframes, mut bytes) = (0u64, 0u64, 0u64, 0u64);
    let mut last_report = started;
    while Instant::now() < end {
        if !switched && started.elapsed() >= Duration::from_secs(args.seconds) / 2 {
            let (p, f) = args.switch.expect("checked");
            println!("switching to {p:?} {f:?}");
            thread.send(VideoCommand::SetProfile(p, f));
            switched = true;
        }
        match thread.events().recv_timeout(Duration::from_millis(200)) {
            Ok(VideoEvent::Config(c)) => println!(
                "stream: {}x{} {:?} {:?} {:?}",
                c.width, c.height, c.preset, c.frame_rate, c.codec
            ),
            Ok(VideoEvent::Frame(f)) => {
                frames += 1;
                repeats += u64::from(f.repeated);
                bytes += f.data.len() as u64;
                if f.keyframe {
                    keyframes += 1;
                    println!(
                        "keyframe at {:.3} s ({}, {} bytes)",
                        f.timestamp_us as f64 / 1e6,
                        f.backend,
                        f.data.len()
                    );
                }
                if let Err(e) = file.write_all(&f.data) {
                    eprintln!("cannot write {}: {e}", path.display());
                    return ExitCode::FAILURE;
                }
            }
            Ok(VideoEvent::EncodeFailed(e)) => eprintln!("encode failed: {e}"),
            Ok(VideoEvent::OpenFailed { size, error }) => {
                eprintln!("no encoder for {size}: {error}")
            }
            Ok(VideoEvent::ProfileLowered {
                to, encode_time, ..
            }) => println!(
                "the encoder took {:.1} ms a frame: lowered to {:?} {:?}",
                encode_time.as_secs_f64() * 1000.0,
                to.0,
                to.1
            ),
            Ok(VideoEvent::ProfileRaised {
                to, encode_time, ..
            }) => println!(
                "the encoder took {:.1} ms a new frame: raised to {:?} {:?}",
                encode_time.as_secs_f64() * 1000.0,
                to.0,
                to.1
            ),
            Err(_) if thread.is_finished() => break,
            Err(_) => {}
        }
        if last_report.elapsed() >= Duration::from_secs(1) {
            last_report = Instant::now();
            let secs = started.elapsed().as_secs_f64();
            println!(
                "{secs:5.1} s: {frames} frames ({:.1} fps), {repeats} repeats, {keyframes} keyframes, {:.2} Mbit/s",
                frames as f64 / secs,
                bytes as f64 * 8.0 / secs / 1e6
            );
        }
    }
    match thread.stop() {
        Ok(stats) => println!("done: {stats:?}"),
        Err(e) => {
            eprintln!("capture ended: {e}");
            return ExitCode::FAILURE;
        }
    }
    println!("wrote {}", path.display());
    if frames == 0 {
        eprintln!("FAILED: no frame encoded");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
