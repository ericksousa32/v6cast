//! codec_check: measures every H.264 encoder and decoder this machine has
//! and writes one log with everything needed to judge them.
//!
//! Run it with no arguments (or `--quick` for a short pass). It writes
//! `codec_check-<date>-<time>.log` in the current directory and prints the
//! same lines. Each case runs in its own child process, so a driver crash
//! or hang only fails that case.
//!
//! On Windows it checks the Media Foundation hardware encoders of every GPU,
//! the encoder the programs pick automatically, Microsoft's software encoder
//! and openh264 (as a reference), then decodes
//! the streams they made with DXVA on every GPU, Microsoft's software
//! decoder and openh264. Last, it captures the primary monitor for a few
//! seconds with Desktop Duplication and with Windows Graphics Capture, as
//! the host does, and a few seconds of the system's audio through the Opus
//! encoder, with whether a window's own audio can be taken (process
//! loopback). Elsewhere only openh264 is checked.
//!
//! The log holds no user or computer name.

mod audio;
mod capture;
mod cases;
mod diagnose;
mod pattern;
mod stats;
mod streamfile;
mod targets;

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use v6cast_media::codec::H264Profile;
use v6cast_media::Resolution;

use cases::{EncodeCase, Kind};

const HELP: &str = "codec_check: checks the H.264 encoders and decoders of this machine.

usage: codec_check [--quick] [--no-small] [--keep-streams]

  --quick         short pass (1080p60 only, about a minute)
  --no-small      skip the 320x192 and 176x144 encoder cases
  --keep-streams  keep the encoded test streams (in the temp directory)

The log file codec_check-<date>-<time>.log is written in the current
directory. It contains no user or computer name. When openh264 cannot
decode an encoder's stream, that stream is saved next to the log as
codec_check-<date>-<time>-<encoder>-<mode>.h264: send it with the log.";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--case") {
        run_case(&args[1..]);
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{HELP}");
        return;
    }
    for a in &args {
        if !matches!(a.as_str(), "--quick" | "--no-small" | "--keep-streams") {
            eprintln!("unknown option {a}\n\n{HELP}");
            std::process::exit(2);
        }
    }
    let options = Options {
        quick: args.iter().any(|a| a == "--quick"),
        small: !args.iter().any(|a| a == "--no-small"),
        keep_streams: args.iter().any(|a| a == "--keep-streams"),
    };
    orchestrate(&options);
}

/// `key=value` arguments of a child case.
fn case_args(args: &[String]) -> HashMap<String, String> {
    args.iter()
        .filter_map(|a| {
            a.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect()
}

fn run_case(args: &[String]) {
    let Some(kind) = args.first() else {
        eprintln!("--case needs a case name");
        std::process::exit(2);
    };
    let kv = case_args(&args[1..]);
    let get = |k: &str| kv.get(k).cloned().unwrap_or_default();
    let num = |k: &str| get(k).parse::<u32>().unwrap_or(0);
    match kind.as_str() {
        "inventory" => cases::run_inventory(),
        "capture" => capture::run_capture(
            &get("method"),
            &get("subject"),
            get("seconds").parse().unwrap_or(3.0),
        ),
        "audio" => audio::run_audio(&get("subject"), get("seconds").parse().unwrap_or(3.0)),
        "swstreams" => cases::run_sw_streams(Path::new(&get("dir"))),
        "decode" => cases::run_decode(
            &get("decoder"),
            &get("subject"),
            Path::new(&get("stream")),
            &get("label"),
        ),
        "encode" => {
            let case = EncodeCase {
                target: get("target"),
                mode: kv.get("mode").cloned().filter(|m| m != "-"),
                resolution: Resolution::new(num("w"), num("h")),
                fps: num("fps"),
                profile: if get("profile") == "baseline" {
                    H264Profile::ConstrainedBaseline
                } else {
                    H264Profile::Main
                },
                kind: match get("kind").as_str() {
                    "probe" => Kind::Probe,
                    "plain" => Kind::Plain,
                    "switch" => Kind::Switch,
                    _ => Kind::Matrix,
                },
                seconds: get("seconds").parse().unwrap_or(3.0),
                keyframe_ms: get("kf").parse().unwrap_or(1000),
                save: kv.get("save").map(PathBuf::from),
                dump: kv.get("dump").map(PathBuf::from),
                subject: get("subject"),
                reference: get("reference") == "1",
            };
            cases::run_encode(&case);
        }
        other => {
            eprintln!("unknown case {other}");
            std::process::exit(2);
        }
    }
}

struct Options {
    quick: bool,
    small: bool,
    keep_streams: bool,
}

/// The log: every line to the console and to the file.
struct Log {
    file: Option<File>,
}

impl Log {
    fn line(&mut self, text: &str) {
        println!("{text}");
        if let Some(f) = &mut self.file {
            let _ = writeln!(f, "{text}");
            let _ = f.flush();
        }
    }
}

/// UTC date and time from the system clock, without a time zone library.
fn utc_now() -> (String, String) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil from days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let (hh, mm, ss) = (rem / 3600, rem / 60 % 60, rem % 60);
    (
        format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02} UTC"),
        format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}"),
    )
}

/// One `@check` record.
#[derive(Clone)]
struct Check {
    subject: String,
    item: String,
    status: String,
    note: String,
}

#[derive(Default)]
struct Records {
    checks: Vec<Check>,
    encoders: Vec<(String, String)>,
    decoders: Vec<(String, String)>,
    probes: Vec<(String, String, bool, f64, f64)>,
    streams: Vec<(PathBuf, String)>,
}

impl Records {
    fn take(&mut self, fields: &[&str]) {
        match fields {
            ["@check", subject, item, status, note] => self.checks.push(Check {
                subject: subject.to_string(),
                item: item.to_string(),
                status: status.to_string(),
                note: note.to_string(),
            }),
            ["@encoder", spec, label] => self.encoders.push((spec.to_string(), label.to_string())),
            ["@decoder", spec, label] => self.decoders.push((spec.to_string(), label.to_string())),
            ["@probe", spec, mode, ok, p95, avg] => self.probes.push((
                spec.to_string(),
                mode.to_string(),
                *ok == "1",
                p95.parse().unwrap_or(0.0),
                avg.parse().unwrap_or(0.0),
            )),
            ["@stream", path, label] => self.streams.push((PathBuf::from(path), label.to_string())),
            _ => {}
        }
    }
}

enum Line {
    Out(String),
    Err(String),
}

/// Runs one case in a child process, logging its lines and keeping its
/// records. A crash, error exit or hang becomes a FAIL for `subject`/`item`.
fn run_child(
    log: &mut Log,
    records: &mut Records,
    args: &[String],
    timeout: Duration,
    subject: &str,
    item: &str,
) {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            log.line(&format!(
                "  !! cannot find this program to start a case: {e}"
            ));
            return;
        }
    };
    let mut child = match Command::new(exe)
        .arg("--case")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            log.line(&format!("  !! cannot start the case process: {e}"));
            return;
        }
    };
    let (tx, rx) = mpsc::channel();
    let mut readers = Vec::new();
    if let Some(out) = child.stdout.take() {
        let tx = tx.clone();
        readers.push(std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let _ = tx.send(Line::Out(line));
            }
        }));
    }
    if let Some(err) = child.stderr.take() {
        let tx = tx.clone();
        readers.push(std::thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                let _ = tx.send(Line::Err(line));
            }
        }));
    }
    drop(tx);
    let started = Instant::now();
    let handle = |log: &mut Log, records: &mut Records, line: Line| match line {
        Line::Out(l) if l.starts_with('@') => records.take(&l.split('\t').collect::<Vec<_>>()),
        Line::Out(l) => log.line(&l),
        Line::Err(l) => log.line(&format!("  stderr: {l}")),
    };
    let status = loop {
        while let Ok(line) = rx.recv_timeout(Duration::from_millis(50)) {
            handle(log, records, line);
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => {}
            Err(e) => {
                log.line(&format!("  !! waiting for the case: {e}"));
                break None;
            }
        }
    };
    for r in readers {
        let _ = r.join();
    }
    while let Ok(line) = rx.try_recv() {
        handle(log, records, line);
    }
    let failure = match status {
        Some(s) if s.success() => None,
        Some(s) => Some(match s.code() {
            Some(code) => format!("case process ended with exit code 0x{:08X}", code as u32),
            None => "case process was killed".to_string(),
        }),
        None => Some(format!(
            "case took longer than {} s and was stopped (hang?)",
            timeout.as_secs()
        )),
    };
    if let Some(why) = failure {
        log.line(&format!("  !! {why}"));
        records.checks.push(Check {
            subject: subject.to_string(),
            item: format!("{item}: process"),
            status: "FAIL".into(),
            note: why,
        });
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

fn system_section(log: &mut Log) {
    log.line("== System");
    #[cfg(windows)]
    {
        use v6cast_media::mf;
        let s = mf::SystemInfo::collect();
        log.line(&format!("os: {}", s.os_line()));
        log.line(&format!(
            "cpu: {}, {} logical processors",
            s.cpu.as_deref().unwrap_or("unknown"),
            s.logical_processors
        ));
        log.line(&format!(
            "memory: {}",
            s.memory_bytes.map_or("unknown".into(), gib)
        ));
        log.line("== GPUs (DXGI adapters)");
        match mf::adapters() {
            Ok(list) => {
                for (n, a) in list.iter().enumerate() {
                    let twin = list[..n]
                        .iter()
                        .find(|b| !a.software && cases::same_card(a, b))
                        .map_or(String::new(), |b| {
                            format!(" (same card as {}, another DXGI entry)", b.label())
                        });
                    log.line(&format!(
                        "{}: {} {}, PCI {:04X}:{:04X} subsys {:08X} rev {:02X}, driver {}, VRAM {}, shared {}, LUID {:x}{}{}",
                        a.label(),
                        a.vendor(),
                        if a.software { "(software adapter)" } else { "" },
                        a.vendor_id,
                        a.device_id,
                        a.subsys_id,
                        a.revision,
                        a.driver_version.as_deref().unwrap_or("unknown"),
                        gib(a.dedicated_video_memory),
                        gib(a.shared_system_memory),
                        a.luid,
                        if a.index == 0 { ", primary adapter" } else { "" },
                        twin
                    ));
                    if a.outputs.is_empty() {
                        log.line("  drives no monitor");
                    }
                    for o in &a.outputs {
                        log.line(&format!(
                            "  monitor {}: {}x{}{}{}",
                            o.device,
                            o.width,
                            o.height,
                            o.refresh_hz
                                .map_or(String::new(), |hz| format!(" @ {hz} Hz")),
                            if o.attached_to_desktop {
                                ""
                            } else {
                                " (not on the desktop)"
                            }
                        ));
                    }
                }
            }
            Err(e) => log.line(&format!("DXGI: {e}")),
        }
    }
    #[cfg(not(windows))]
    {
        log.line(&format!(
            "os: {} ({})",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
        log.line(&format!(
            "cpu: {} logical processors",
            std::thread::available_parallelism().map_or(0, |n| n.get())
        ));
    }
}

/// Arguments for an encode case.
#[allow(clippy::too_many_arguments)]
fn encode_args(
    target: &str,
    mode: &str,
    r: (u32, u32),
    fps: u32,
    profile: &str,
    kind: &str,
    seconds: f64,
    kf_ms: u64,
    save: Option<&Path>,
    dump: Option<&Path>,
    subject: &str,
    reference: bool,
) -> Vec<String> {
    let mut a = vec![
        "encode".to_string(),
        format!("target={target}"),
        format!("mode={mode}"),
        format!("w={}", r.0),
        format!("h={}", r.1),
        format!("fps={fps}"),
        format!("profile={profile}"),
        format!("kind={kind}"),
        format!("seconds={seconds}"),
        format!("kf={kf_ms}"),
        format!("subject={subject}"),
        format!("reference={}", u8::from(reference)),
    ];
    if let Some(p) = save {
        a.push(format!("save={}", p.display()));
    }
    if let Some(p) = dump {
        a.push(format!("dump={}", p.display()));
    }
    a
}

/// A file-name-safe short form of an encoder label, for dumped streams.
fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').chars().take(60).collect()
}

fn item_of(r: (u32, u32), fps: u32, profile: &str) -> String {
    let p = if profile == "baseline" {
        "Baseline"
    } else {
        "Main"
    };
    format!("{}x{} {fps} {p}", r.0, r.1)
}

/// How long each capture method is measured.
const CAPTURE_SECONDS: u32 = 3;
const AUDIO_SECONDS: u32 = 4;

fn orchestrate(o: &Options) {
    let started = Instant::now();
    let (when, stamp) = utc_now();
    let name = format!("codec_check-{stamp}.log");
    let file = File::create(&name).ok();
    let mut log = Log { file };
    if log.file.is_none() {
        println!("(could not create {name}; printing only)");
    }
    log.line(&format!(
        "v6cast codec_check {} (commit {}), {} mode",
        env!("CARGO_PKG_VERSION"),
        option_env!("V6CAST_COMMIT").map_or("unknown", |c| &c[..c.len().min(12)]),
        if o.quick { "quick" } else { "full" }
    ));
    log.line(&format!("started {when}"));
    system_section(&mut log);

    let mut rec = Records::default();
    run_child(
        &mut log,
        &mut rec,
        &["inventory".into()],
        Duration::from_secs(60),
        "inventory",
        "list transforms",
    );

    let dir = std::env::temp_dir().join(format!("v6cast-codec-check-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let hardware: Vec<(String, String)> = rec
        .encoders
        .iter()
        .filter(|(s, _)| s.starts_with("mf-hw:"))
        .cloned()
        .collect();
    let software_mf: Option<(String, String)> = rec
        .encoders
        .iter()
        .find(|(s, _)| s.starts_with("mf-sw:"))
        .cloned();
    let decoders = rec.decoders.clone();

    // 1. Which input mode each hardware encoder takes, and how fast.
    let mut chosen: Vec<(String, String, String)> = Vec::new();
    if !hardware.is_empty() {
        log.line("== Encoder input modes (1920x1080 30 Main, 1 s each)");
    }
    for (spec, label) in &hardware {
        let subject = format!("encoder {label}");
        for mode in ["texture", "device-manager", "system-memory"] {
            let args = encode_args(
                spec,
                mode,
                (1920, 1080),
                30,
                "main",
                "probe",
                1.0,
                1000,
                None,
                Some(Path::new(&format!(
                    "codec_check-{stamp}-{}-{mode}.h264",
                    slug(label)
                ))),
                &format!("{subject} [{mode} probe]"),
                false,
            );
            run_child(
                &mut log,
                &mut rec,
                &args,
                Duration::from_secs(45),
                &subject,
                &format!("probe {mode}"),
            );
        }
        let best = rec
            .probes
            .iter()
            .filter(|p| &p.0 == spec && p.2)
            .min_by(|a, b| a.3.total_cmp(&b.3))
            .cloned();
        match best {
            Some(p) => {
                log.line(&format!(
                    ">> {label}: using input mode {} (p95 {:.2} ms, avg {:.2} ms in the probe)",
                    p.1, p.3, p.4
                ));
                chosen.push((spec.clone(), label.clone(), p.1));
            }
            None => {
                log.line(&format!(
                    ">> {label}: no input mode worked; one more probe with Baseline (CAVLC) to narrow it down, then skipping its other cases"
                ));
                let args = encode_args(
                    spec,
                    "system-memory",
                    (1920, 1080),
                    30,
                    "baseline",
                    "probe",
                    1.0,
                    1000,
                    None,
                    Some(Path::new(&format!(
                        "codec_check-{stamp}-{}-baseline.h264",
                        slug(label)
                    ))),
                    &format!("{subject} [Baseline diagnosis]"),
                    false,
                );
                run_child(
                    &mut log,
                    &mut rec,
                    &args,
                    Duration::from_secs(45),
                    &subject,
                    "Baseline diagnosis",
                );
                rec.checks.push(Check {
                    subject,
                    item: "input modes".into(),
                    status: "FAIL".into(),
                    note: "no input mode produced a correct stream".into(),
                });
            }
        }
    }

    // 2. The preset matrix and edge cases per hardware encoder.
    let sizes: &[(u32, u32)] = if o.quick {
        &[(1920, 1080)]
    } else {
        &[(1280, 720), (1920, 1080), (2560, 1440)]
    };
    let rates: &[u32] = if o.quick { &[60] } else { &[30, 60] };
    for (n, (spec, label, mode)) in chosen.iter().enumerate() {
        let subject = format!("encoder {label}");
        log.line(&format!("== {subject} (input mode {mode})"));
        for &size in sizes {
            for &fps in rates {
                for profile in ["main", "baseline"] {
                    let save =
                        (fps == 60 && profile == "main" && (size.1 == 1080 || size.1 == 1440))
                            .then(|| dir.join(format!("hw{n}-{}p60-main.v6s", size.1)));
                    let dump = (fps == 60 && profile == "main" && size.1 == 1080).then(|| {
                        PathBuf::from(format!("codec_check-{stamp}-{}-1080p60.h264", slug(label)))
                    });
                    let args = encode_args(
                        spec,
                        mode,
                        size,
                        fps,
                        profile,
                        "matrix",
                        4.0,
                        2000,
                        save.as_deref(),
                        dump.as_deref(),
                        &subject,
                        false,
                    );
                    run_child(
                        &mut log,
                        &mut rec,
                        &args,
                        Duration::from_secs(60),
                        &subject,
                        &item_of(size, fps, profile),
                    );
                }
            }
        }
        if !o.quick {
            log.line(&format!("== {subject}: edge cases"));
            let mut edges: Vec<(Vec<String>, String)> = vec![
                (
                    encode_args(
                        spec,
                        mode,
                        (1920, 1080),
                        60,
                        "main",
                        "switch",
                        1.0,
                        1000,
                        Some(&dir.join(format!("hw{n}-switch.v6s"))),
                        None,
                        &subject,
                        false,
                    ),
                    "1920x1080 then 1280x720".into(),
                ),
                (
                    encode_args(
                        spec,
                        mode,
                        (1280, 720),
                        60,
                        "main",
                        "plain",
                        2.0,
                        250,
                        None,
                        None,
                        &subject,
                        false,
                    ),
                    "keyframe every 250 ms".into(),
                ),
                (
                    encode_args(
                        spec,
                        mode,
                        (1366, 768),
                        60,
                        "main",
                        "plain",
                        2.0,
                        1000,
                        None,
                        None,
                        &subject,
                        false,
                    ),
                    "1366x768".into(),
                ),
            ];
            if o.small {
                for size in [(320, 192), (176, 144)] {
                    edges.push((
                        encode_args(
                            spec, mode, size, 30, "main", "plain", 1.0, 1000, None, None, &subject,
                            false,
                        ),
                        format!("{}x{}", size.0, size.1),
                    ));
                }
            }
            for (args, item) in edges {
                run_child(
                    &mut log,
                    &mut rec,
                    &args,
                    Duration::from_secs(60),
                    &subject,
                    &item,
                );
            }
        }
    }

    // 3. What the programs open: the automatic choice, as the host makes it.
    {
        let subject = "encoder automatic choice (as the programs open it)".to_string();
        log.line(&format!("== {subject}"));
        let dump = PathBuf::from(format!("codec_check-{stamp}-auto.h264"));
        let args = encode_args(
            "auto",
            "-",
            (1920, 1080),
            30,
            "main",
            "matrix",
            4.0,
            2000,
            None,
            Some(&dump),
            &subject,
            false,
        );
        run_child(
            &mut log,
            &mut rec,
            &args,
            Duration::from_secs(90),
            &subject,
            &item_of((1920, 1080), 30, "main"),
        );
    }

    // 4. Microsoft's software encoder and openh264, for comparison.
    if let Some((spec, label)) = &software_mf {
        let subject = format!("encoder {label}");
        log.line(&format!("== {subject}"));
        let rates: &[u32] = if o.quick { &[30] } else { &[30, 60] };
        for &fps in rates {
            let args = encode_args(
                spec,
                "system-memory",
                (1920, 1080),
                fps,
                "main",
                "matrix",
                4.0,
                2000,
                None,
                None,
                &subject,
                false,
            );
            run_child(
                &mut log,
                &mut rec,
                &args,
                Duration::from_secs(60),
                &subject,
                &item_of((1920, 1080), fps, "main"),
            );
        }
    }
    {
        let subject = "encoder openh264 (reference)".to_string();
        log.line(&format!("== {subject}"));
        let list: &[((u32, u32), u32)] = if o.quick {
            &[((1920, 1080), 30)]
        } else {
            &[((1280, 720), 30), ((1920, 1080), 30), ((1920, 1080), 60)]
        };
        for &(size, fps) in list {
            let args = encode_args(
                "openh264", "-", size, fps, "baseline", "matrix", 4.0, 2000, None, None, &subject,
                true,
            );
            run_child(
                &mut log,
                &mut rec,
                &args,
                Duration::from_secs(90),
                &subject,
                &item_of(size, fps, "baseline"),
            );
        }
    }

    // 5. Decoders, on every stream made above.
    log.line("== openh264 streams for the decoders");
    run_child(
        &mut log,
        &mut rec,
        &["swstreams".into(), format!("dir={}", dir.display())],
        Duration::from_secs(120),
        "streams",
        "openh264 streams",
    );
    let streams = rec.streams.clone();
    for (spec, label) in &decoders {
        let subject = format!("decoder {label}");
        log.line(&format!("== {subject}"));
        for (path, stream_label) in &streams {
            let args = vec![
                "decode".to_string(),
                format!("decoder={spec}"),
                format!("stream={}", path.display()),
                format!("label={stream_label}"),
                format!("subject={subject}"),
            ];
            run_child(
                &mut log,
                &mut rec,
                &args,
                Duration::from_secs(90),
                &subject,
                stream_label,
            );
        }
    }
    // 6. Screen capture of the primary monitor, with each method.
    if cfg!(windows) {
        for method in ["dda", "wgc"] {
            let subject = format!("capture {}", capture::method_name(method));
            log.line(&format!(
                "== {subject} (primary monitor, {CAPTURE_SECONDS} s)"
            ));
            log.line("  (move the mouse or keep a video playing on the primary monitor meanwhile)");
            let args = vec![
                "capture".to_string(),
                format!("method={method}"),
                format!("seconds={CAPTURE_SECONDS}"),
                format!("subject={subject}"),
            ];
            run_child(
                &mut log,
                &mut rec,
                &args,
                Duration::from_secs(30),
                &subject,
                "primary monitor",
            );
        }
    }

    // 7. Audio: the system loopback through Opus, and process loopback.
    if cfg!(windows) {
        let subject = "audio";
        log.line(&format!("== {subject} (system audio, {AUDIO_SECONDS} s)"));
        log.line("  (keep some sound playing meanwhile, a video or music; a quiet beep follows)");
        let args = vec![
            "audio".to_string(),
            format!("seconds={AUDIO_SECONDS}"),
            format!("subject={subject}"),
        ];
        run_child(
            &mut log,
            &mut rec,
            &args,
            Duration::from_secs(30),
            subject,
            "system audio",
        );
    }

    if o.keep_streams {
        log.line("(test streams kept in the temp directory)");
    } else {
        let _ = std::fs::remove_dir_all(&dir);
    }

    summary(&mut log, &rec, &chosen);
    log.line(&format!(
        "finished in {:.0} s",
        started.elapsed().as_secs_f64()
    ));
    if log.file.is_some() {
        println!("\nlog written to {name}");
    }
}

fn summary(log: &mut Log, rec: &Records, chosen: &[(String, String, String)]) {
    log.line("== Summary");
    let mut subjects: Vec<&str> = Vec::new();
    for c in &rec.checks {
        if !subjects.contains(&c.subject.as_str()) {
            subjects.push(&c.subject);
        }
    }
    let mut totals = HashMap::new();
    for subject in &subjects {
        log.line(subject);
        let mut counts: HashMap<&str, u32> = HashMap::new();
        for c in rec.checks.iter().filter(|c| c.subject == *subject) {
            *counts.entry(c.status.as_str()).or_default() += 1;
            *totals.entry(c.status.clone()).or_insert(0u32) += 1;
            if c.status != "OK" {
                log.line(&format!("  {:<4} {}: {}", c.status, c.item, c.note));
            }
        }
        log.line(&format!(
            "  => {} OK, {} WARN, {} FAIL, {} INFO",
            counts.get("OK").unwrap_or(&0),
            counts.get("WARN").unwrap_or(&0),
            counts.get("FAIL").unwrap_or(&0),
            counts.get("INFO").unwrap_or(&0)
        ));
    }
    log.line("== Verdict per encoder, decoder, capture method and audio");
    for subject in &subjects {
        if !["encoder", "decoder", "capture", "audio"]
            .iter()
            .any(|p| subject.starts_with(p))
        {
            continue;
        }
        let fails: Vec<&Check> = rec
            .checks
            .iter()
            .filter(|c| c.subject == *subject && c.status == "FAIL")
            .collect();
        let warns = rec
            .checks
            .iter()
            .filter(|c| c.subject == *subject && c.status == "WARN")
            .count();
        let mode = chosen
            .iter()
            .find(|(_, label, _)| subject.ends_with(label.as_str()))
            .map_or(String::new(), |(_, _, m)| format!(" (input mode {m})"));
        let verdict = if fails.is_empty() && warns == 0 {
            "every check OK".to_string()
        } else if fails.is_empty() {
            format!("usable, {warns} warnings")
        } else {
            let mut items: Vec<&str> = fails.iter().map(|c| c.item.as_str()).collect();
            items.truncate(6);
            format!(
                "{} failures: {}{}",
                fails.len(),
                items.join("; "),
                if fails.len() > 6 { "; ..." } else { "" }
            )
        };
        log.line(&format!("{subject}{mode}: {verdict}"));
    }
    log.line(&format!(
        "total: {} OK, {} WARN, {} FAIL, {} INFO",
        totals.get("OK").unwrap_or(&0),
        totals.get("WARN").unwrap_or(&0),
        totals.get("FAIL").unwrap_or(&0),
        totals.get("INFO").unwrap_or(&0)
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_dates() {
        let (when, stamp) = utc_now();
        assert!(when.ends_with("UTC") && when.len() == 23, "{when}");
        assert_eq!(stamp.len(), 15);
    }

    #[test]
    fn timestamps_map_back_to_indices() {
        for fps in [30, 60] {
            for i in [0, 1, 59, 60, 179] {
                assert_eq!(cases::index_of(cases::ts_of(i, fps), fps), i);
            }
        }
    }
}
