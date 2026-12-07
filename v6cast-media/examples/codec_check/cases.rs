//! The cases a child process runs. Each prints log lines and `@` records
//! (tab-separated) that the parent turns into the summary:
//!
//! * `@check <subject> <item> <OK|WARN|FAIL|INFO> <note>`
//! * `@encoder <spec> <label>` and `@decoder <spec> <label>` (inventory)
//! * `@probe <spec> <mode> <1|0> <p95 ms> <avg ms>`
//! * `@stream <path> <label>`

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use v6cast_media::codec::software::{SoftwareDecoder, SoftwareEncoder};
use v6cast_media::codec::{
    bitrate_range, h264, EncoderConfig, H264Profile, VideoDecoder, VideoEncoder,
};
use v6cast_media::{FrameRate, Preset, Resolution, YuvFrame};

use crate::pattern::Pattern;
use crate::stats::{max_diff, psnr_frames, Summary};
use crate::streamfile::{Record, Stream};
use crate::targets::{Dec, Enc};

pub fn check(subject: &str, item: &str, status: &str, note: &str) {
    println!("@check\t{subject}\t{item}\t{status}\t{note}");
    println!("  [{status}] {item}: {note}");
}

fn mbit(bps: f64) -> String {
    format!("{:.2} Mbit/s", bps / 1e6)
}

pub fn ts_of(index: u32, fps: u32) -> u64 {
    u64::from(index) * 1_000_000 / u64::from(fps)
}

pub fn index_of(ts_us: u64, fps: u32) -> u32 {
    ((ts_us * u64::from(fps) + 500_000) / 1_000_000) as u32
}

fn preset_for(r: Resolution) -> Preset {
    if r.height <= 720 {
        Preset::P720
    } else if r.height <= 1080 {
        Preset::P1080
    } else {
        Preset::P1440
    }
}

/// What an encode case does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The full check: keyframe requests, runtime bitrate change, 4 s.
    Matrix,
    /// 1 s at the given size: does the input mode work at all, and how fast.
    Probe,
    /// Just encode and decode (small and odd sizes, short keyframe period).
    Plain,
    /// 1 s at the given size, then a new encoder at 1280x720 for 1 s.
    Switch,
}

pub struct EncodeCase {
    pub target: String,
    pub mode: Option<String>,
    pub resolution: Resolution,
    pub fps: u32,
    pub profile: H264Profile,
    pub kind: Kind,
    pub seconds: f64,
    pub keyframe_ms: u64,
    pub save: Option<PathBuf>,
    /// Where to write the raw stream (Annex B) if openh264 cannot decode it.
    pub dump: Option<PathBuf>,
    pub subject: String,
    /// A reference backend, not a candidate: slowness is informational.
    pub reference: bool,
}

impl EncodeCase {
    fn item(&self) -> String {
        let profile = match self.profile {
            H264Profile::Main => "Main",
            H264Profile::ConstrainedBaseline => "Baseline",
        };
        let what = match self.kind {
            Kind::Matrix | Kind::Probe => String::new(),
            Kind::Plain if self.keyframe_ms < 1000 => {
                format!(" keyframe every {} ms", self.keyframe_ms)
            }
            Kind::Plain => String::new(),
            Kind::Switch => " then 1280x720".into(),
        };
        format!(
            "{}x{} {} {}{}",
            self.resolution.width, self.resolution.height, self.fps, profile, what
        )
    }
}

struct Out {
    input: u32,
    index: u32,
    keyframe: bool,
    ms: f64,
    resolution: Resolution,
    data: Vec<u8>,
}

#[derive(Default)]
struct Segment {
    outs: Vec<Out>,
    empty_ms: Vec<f64>,
    errors: Vec<String>,
    late: u32,
    frames: u32,
    bitrate_change: Option<(Result<(), String>, f64)>,
}

struct Plan {
    requests: Vec<u32>,
    bitrate_change: Option<(u32, u32)>,
}

fn run_segment(enc: &mut Enc, pattern: &Pattern, fps: u32, frames: u32, plan: &Plan) -> Segment {
    let mut seg = Segment {
        frames,
        ..Default::default()
    };
    let period = Duration::from_secs_f64(1.0 / f64::from(fps));
    let start = Instant::now();
    let mut next = pattern.frame(0);
    for i in 0..frames {
        let due = start + period * i;
        let now = Instant::now();
        if now < due {
            std::thread::sleep(due - now);
        } else if now - due > period {
            seg.late += 1;
        }
        if plan.requests.contains(&i) {
            enc.as_dyn().request_keyframe();
        }
        if let Some((at, bps)) = plan.bitrate_change {
            if at == i {
                let t = Instant::now();
                let r = enc.as_dyn().set_bitrate(bps).map_err(|e| e.to_string());
                seg.bitrate_change = Some((r, t.elapsed().as_secs_f64() * 1000.0));
            }
        }
        let t0 = Instant::now();
        let result = enc.encode(&next, ts_of(i, fps));
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        match result {
            Ok(Some(out)) => seg.outs.push(Out {
                input: i,
                index: index_of(out.timestamp_us, fps),
                keyframe: out.keyframe,
                ms,
                resolution: pattern.resolution(),
                data: out.data,
            }),
            Ok(None) => seg.empty_ms.push(ms),
            Err(e) => {
                if seg.errors.len() < 3 {
                    println!("  encode error at frame {i}: {e}");
                }
                seg.errors.push(e.to_string());
                if seg.errors.len() >= 5 {
                    println!("  stopping after 5 encode errors");
                    break;
                }
            }
        }
        if i + 1 < frames {
            next = pattern.frame(i + 1);
        }
    }
    seg
}

/// What a decoder made of the encoded frames.
#[derive(Default)]
struct RefDecode {
    pictures: u32,
    errors: u32,
    wrong_size: u32,
    psnr_y: Vec<f64>,
    psnr_uv: Vec<f64>,
    /// Position in `outs` and PSNR Y of each picture compared.
    per_frame: Vec<(usize, f64)>,
    /// Per frame: "picture", "no picture" or the error.
    outcomes: Vec<String>,
}

impl RefDecode {
    fn complete(&self, frames: usize) -> bool {
        self.errors == 0 && self.wrong_size == 0 && self.pictures as usize == frames
    }
}

/// Decodes `outs` with `decode`, matching pictures to frames in order.
fn decode_outs(
    outs: &[Out],
    fps: u32,
    mut decode: impl FnMut(&[u8]) -> Result<Option<YuvFrame>, String>,
) -> RefDecode {
    let mut r = RefDecode::default();
    let mut patterns: HashMap<Resolution, Pattern> = HashMap::new();
    let mut waiting: VecDeque<usize> = VecDeque::new();
    for (n, out) in outs.iter().enumerate() {
        waiting.push_back(n);
        match decode(&out.data) {
            Ok(Some(picture)) => {
                r.pictures += 1;
                r.outcomes.push("picture".into());
                let m = waiting.pop_front().unwrap_or(n);
                let src = &outs[m];
                let pattern = patterns
                    .entry(src.resolution)
                    .or_insert_with(|| Pattern::new(src.resolution, fps));
                match psnr_frames(&picture, &pattern.frame(src.index)) {
                    Some((y, uv)) => {
                        r.psnr_y.push(y);
                        r.psnr_uv.push(uv);
                        r.per_frame.push((m, y));
                    }
                    None => r.wrong_size += 1,
                }
            }
            Ok(None) => r.outcomes.push("no picture".into()),
            Err(e) => {
                waiting.pop_back();
                r.errors += 1;
                r.outcomes.push(format!("error: {e}"));
            }
        }
    }
    r
}

fn decode_with_openh264(outs: &[Out], fps: u32) -> RefDecode {
    match SoftwareDecoder::new() {
        Ok(mut dec) => decode_outs(outs, fps, |au| {
            dec.decode(au)
                .map_err(|e| crate::diagnose::openh264_state(&e.to_string()))
        }),
        Err(e) => RefDecode {
            errors: outs.len() as u32,
            outcomes: vec![format!("error: {e}"); outs.len()],
            ..Default::default()
        },
    }
}

/// The frames with the lowest PSNR Y, for the log.
fn worst_frames(outs: &[Out], rd: &RefDecode) -> String {
    let mut v = rd.per_frame.clone();
    v.sort_by(|a, b| a.1.total_cmp(&b.1));
    let avg_size =
        outs.iter().map(|o| o.data.len()).sum::<usize>() as f64 / outs.len().max(1) as f64;
    v.iter()
        .take(3)
        .map(|&(m, y)| {
            let o = &outs[m];
            format!(
                "frame {} {:.1} dB ({}{} B, {:.1}x the average size)",
                o.index,
                y,
                if o.keyframe { "IDR, " } else { "" },
                o.data.len(),
                o.data.len() as f64 / avg_size.max(1.0)
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Profile, entropy coding, B-slices and SPS size of an encoded stream.
struct StreamFacts {
    profiles: Vec<String>,
    cabac: Option<bool>,
    b_slices: u32,
    idr_without_sps: u32,
    sps_sizes: Vec<Resolution>,
    first_profile: Option<h264::SpsProfile>,
}

fn stream_facts(outs: &[Out]) -> StreamFacts {
    let mut f = StreamFacts {
        profiles: Vec::new(),
        cabac: None,
        b_slices: 0,
        idr_without_sps: 0,
        sps_sizes: Vec::new(),
        first_profile: None,
    };
    for out in outs {
        let units = h264::nal_units(&out.data);
        let has_sps = units.iter().any(|(t, _)| *t == h264::NAL_SPS);
        for (t, payload) in &units {
            match *t {
                h264::NAL_SPS => {
                    if let Some(p) = h264::sps_profile(payload) {
                        let text = format!(
                            "{} (profile_idc {}, constraint flags 0x{:02X}, level {}.{})",
                            p.name(),
                            p.profile_idc,
                            p.constraint_flags,
                            p.level_idc / 10,
                            p.level_idc % 10
                        );
                        if !f.profiles.contains(&text) {
                            f.profiles.push(text);
                        }
                        f.first_profile.get_or_insert(p);
                    }
                    if let Some(size) = h264::sps_resolution(payload) {
                        if !f.sps_sizes.contains(&size) {
                            f.sps_sizes.push(size);
                        }
                    }
                }
                h264::NAL_PPS => {
                    if let Some(c) = h264::pps_cabac(payload) {
                        f.cabac = Some(f.cabac.unwrap_or(false) || c);
                    }
                }
                1 | 5 if h264::slice_type(payload) == Some(1) => f.b_slices += 1,
                _ => {}
            }
        }
        if out.keyframe && !has_sps {
            f.idr_without_sps += 1;
        }
    }
    f
}

pub fn run_encode(c: &EncodeCase) {
    let subject = c.subject.as_str();
    let item = c.item();
    // A reference backend is not a candidate: its problems are information.
    // So is openh264 when the automatic choice lands on it (no GPU encoder):
    // its limits are known and measured in the openh264 section.
    let reference = std::cell::Cell::new(c.reference);
    let chk = |item: &str, status: &str, note: &str| {
        let status = if reference.get() && status != "OK" {
            "INFO"
        } else {
            status
        };
        check(subject, item, status, note)
    };
    let r = c.resolution;
    let rate = if c.fps == 30 {
        FrameRate::Fps30
    } else {
        FrameRate::Fps60
    };
    let range = bitrate_range(preset_for(r), rate);
    let config = EncoderConfig {
        resolution: r,
        frame_rate: rate,
        bitrate_bps: range.default_bps,
        keyframe_interval: Duration::from_millis(c.keyframe_ms),
        profile: c.profile,
    };
    println!(
        "--- {subject} | {item}: {} target, keyframe every {} ms, {:.1} s, input mode {}",
        mbit(f64::from(config.bitrate_bps)),
        c.keyframe_ms,
        c.seconds,
        c.mode.as_deref().unwrap_or("-")
    );
    let opened = Instant::now();
    let (mut enc, setup) = match Enc::open(&c.target, c.mode.as_deref(), &config) {
        Ok(v) => v,
        Err(e) => {
            chk(&format!("{item}: open"), "FAIL", &e);
            if c.kind == Kind::Probe {
                println!(
                    "@probe\t{}\t{}\t0\t0\t0",
                    c.target,
                    c.mode.as_deref().unwrap_or("-")
                );
            }
            return;
        }
    };
    for line in setup {
        println!("  {line}");
    }
    if let Enc::Auto(e) = &enc {
        if e.backend() == v6cast_media::codec::Backend::Software {
            println!("  no hardware encoder chosen: openh264's known limits count as information");
            reference.set(true);
        }
    }
    println!(
        "  open took {:.1} ms",
        opened.elapsed().as_secs_f64() * 1000.0
    );

    let fps = c.fps;
    let frames = (c.seconds * f64::from(fps)).round() as u32;
    let f = fps;
    // Matrix schedule (4 s, IDR every 2 s as in the host): bitrate measured
    // from 0.25 s to 1.75 s, halved at 1.75 s and measured again from 2.25 s
    // to 3.25 s; keyframes asked just before the periodic one at 2 s, then
    // at 3.25 s and on the very next frame.
    let (r0, r1) = (2 * f - 1, f * 13 / 4);
    let plan = if c.kind == Kind::Matrix {
        Plan {
            requests: vec![r0, r1, r1 + 1],
            bitrate_change: Some((f * 7 / 4, config.bitrate_bps / 2)),
        }
    } else {
        Plan {
            requests: Vec::new(),
            bitrate_change: None,
        }
    };
    let pattern = Pattern::new(r, fps);
    let mut seg = run_segment(&mut enc, &pattern, fps, frames, &plan);
    for line in enc.counter_lines() {
        println!("  {line}");
    }
    drop(enc);

    let mut switch_ok = None;
    if c.kind == Kind::Switch {
        let r2 = Resolution::new(1280, 720);
        let config2 = EncoderConfig {
            resolution: r2,
            bitrate_bps: bitrate_range(Preset::P720, rate).default_bps,
            ..config.clone()
        };
        let t = Instant::now();
        match Enc::open(&c.target, c.mode.as_deref(), &config2) {
            Ok((mut enc2, _)) => {
                println!(
                    "  reopened at 1280x720 in {:.1} ms",
                    t.elapsed().as_secs_f64() * 1000.0
                );
                let p2 = Pattern::new(r2, fps);
                let seg2 = run_segment(&mut enc2, &p2, fps, frames, &plan);
                let n2 = seg2.outs.len();
                switch_ok = Some(Ok((n2, seg2.errors.len())));
                seg.outs.extend(seg2.outs);
                seg.errors.extend(seg2.errors);
                seg.empty_ms.extend(seg2.empty_ms);
                seg.frames += seg2.frames;
            }
            Err(e) => switch_ok = Some(Err(e)),
        }
    }

    let outs = &seg.outs;
    let budget = 1000.0 / f64::from(fps);
    let all: Vec<f64> = outs.iter().map(|o| o.ms).collect();
    let key: Vec<f64> = outs.iter().filter(|o| o.keyframe).map(|o| o.ms).collect();
    let delta: Vec<f64> = outs.iter().filter(|o| !o.keyframe).map(|o| o.ms).collect();
    let s_all = Summary::of(&all);
    println!(
        "  frames: {} submitted, {} out, {} calls without output, {} errors, {} late starts",
        seg.frames,
        outs.len(),
        seg.empty_ms.len(),
        seg.errors.len(),
        seg.late
    );
    println!("  encode time (call that returned a frame): {}", s_all.ms());
    println!("  encode time, keyframes: {}", Summary::of(&key).ms());
    println!("  encode time, other frames: {}", Summary::of(&delta).ms());
    if !seg.empty_ms.is_empty() {
        println!(
            "  encode time, calls without output: {}",
            Summary::of(&seg.empty_ms).ms()
        );
    }
    let max_delay = outs
        .iter()
        .map(|o| o.input.saturating_sub(o.index))
        .max()
        .unwrap_or(0);
    let first_out = outs.first().map(|o| o.input);
    println!(
        "  delay: first output on call {}, most frames held {}",
        first_out.map_or("-".into(), |v| v.to_string()),
        max_delay
    );

    if outs.is_empty() {
        let why = seg
            .errors
            .first()
            .cloned()
            .unwrap_or_else(|| "no output at all".into());
        chk(&format!("{item}: encode"), "FAIL", &why);
        if c.kind == Kind::Probe {
            println!(
                "@probe\t{}\t{}\t0\t0\t0",
                c.target,
                c.mode.as_deref().unwrap_or("-")
            );
        }
        return;
    }
    let errors_note = if seg.errors.is_empty() {
        String::new()
    } else {
        format!(", {} errors: {}", seg.errors.len(), seg.errors[0])
    };

    // Speed.
    let (status, note) = if reference.get() && s_all.avg > budget {
        (
            "INFO",
            format!(
                "reference only: avg {:.1} ms over the {budget:.1} ms budget",
                s_all.avg
            ),
        )
    } else if s_all.p95 <= budget && seg.errors.is_empty() {
        (
            "OK",
            format!(
                "p95 {:.2} ms of {budget:.1} ms budget{errors_note}",
                s_all.p95
            ),
        )
    } else if s_all.avg <= budget {
        (
            "WARN",
            format!(
                "avg {:.2} ms fits, p95 {:.2} ms over the {budget:.1} ms budget{errors_note}",
                s_all.avg, s_all.p95
            ),
        )
    } else {
        (
            "FAIL",
            format!(
                "avg {:.2} ms over the {budget:.1} ms budget{errors_note}",
                s_all.avg
            ),
        )
    };
    chk(&format!("{item}: real time"), status, &note);

    // Latency inside the encoder.
    let (status, note) = match (max_delay, seg.empty_ms.len()) {
        (0, 0) => ("OK", "every frame came out of its own call".to_string()),
        (0, n) => ("WARN", format!("{n} calls returned nothing")),
        (1, _) => (
            "WARN",
            "holds 1 frame (adds one frame of latency)".to_string(),
        ),
        (d, _) => ("FAIL", format!("holds up to {d} frames")),
    };
    chk(&format!("{item}: encoder delay"), status, &note);

    // Decodability and quality (openh264).
    let rd = decode_with_openh264(outs, fps);
    let py = Summary::of(&rd.psnr_y);
    let puv = Summary::of(&rd.psnr_uv);
    println!(
        "  openh264 decode: {} pictures from {} frames, {} errors, {} wrong size; PSNR Y avg {:.2} dB min {:.2} dB, UV avg {:.2} dB min {:.2} dB",
        rd.pictures,
        outs.len(),
        rd.errors,
        rd.wrong_size,
        py.avg,
        py.min,
        puv.avg,
        puv.min
    );
    if !rd.per_frame.is_empty() {
        println!("  lowest PSNR Y: {}", worst_frames(outs, &rd));
    }
    let openh264_ok = rd.complete(outs.len());
    let quality_note = |py: &Summary, puv: &Summary| {
        if py.avg >= 30.0 && puv.avg >= 30.0 {
            (
                "OK",
                format!(
                    "PSNR Y {:.1} dB (min {:.1}), UV {:.1} dB",
                    py.avg, py.min, puv.avg
                ),
            )
        } else if py.avg >= 25.0 {
            (
                "WARN",
                format!(
                    "low PSNR: Y {:.1} dB (min {:.1}), UV {:.1} dB",
                    py.avg, py.min, puv.avg
                ),
            )
        } else {
            (
                "FAIL",
                format!(
                    "PSNR Y {:.1} dB, UV {:.1} dB: picture is wrong (input layout?)",
                    py.avg, puv.avg
                ),
            )
        }
    };
    let (status, note) = if !openh264_ok {
        let first_error = rd
            .outcomes
            .iter()
            .position(|o| o.starts_with("error"))
            .map_or(String::new(), |n| {
                format!(
                    "; first error at frame {}: {}",
                    outs[n].index,
                    rd.outcomes[n].trim_start_matches("error: ")
                )
            });
        (
            "FAIL",
            format!(
                "{} of {} decoded, {} errors, {} wrong size{first_error}",
                rd.pictures,
                outs.len(),
                rd.errors,
                rd.wrong_size
            ),
        )
    } else {
        quality_note(&py, &puv)
    };
    chk(&format!("{item}: decodes (openh264)"), status, &note);

    // When openh264 refuses the stream: what is in it, whether Microsoft's
    // decoder takes it, and the stream itself for a closer look.
    let mut other_ok: Option<(Summary, Summary)> = None;
    if !openh264_ok {
        let frames: Vec<crate::diagnose::Frame<'_>> = outs
            .iter()
            .zip(&rd.outcomes)
            .map(|(o, outcome)| crate::diagnose::Frame {
                index: o.index,
                keyframe: o.keyframe,
                data: &o.data,
                decoded: outcome == "picture",
                outcome: format!("openh264 {outcome}"),
            })
            .collect();
        for line in crate::diagnose::report(&frames) {
            println!("{line}");
        }
        for (spec, name) in other_decoders(&c.target) {
            let result = match Dec::open(&spec) {
                Ok((mut d, _)) => {
                    let r = decode_outs(outs, fps, |au| {
                        d.decode(au).map(|(p, _, _)| p).map_err(|e| e.to_string())
                    });
                    Ok(r)
                }
                Err(e) => Err(e),
            };
            match result {
                Ok(r) => {
                    let (y, uv) = (Summary::of(&r.psnr_y), Summary::of(&r.psnr_uv));
                    println!(
                        "  {name} decode: {} pictures from {} frames, {} errors, {} wrong size; PSNR Y avg {:.2} dB min {:.2} dB",
                        r.pictures,
                        outs.len(),
                        r.errors,
                        r.wrong_size,
                        y.avg,
                        y.min
                    );
                    if let Some(n) = r.outcomes.iter().position(|o| o.starts_with("error")) {
                        println!(
                            "  {name}: first error at frame {}: {}",
                            outs[n].index, r.outcomes[n]
                        );
                    }
                    let complete = r.complete(outs.len());
                    let (status, note) = if complete {
                        quality_note(&y, &uv)
                    } else {
                        (
                            "FAIL",
                            format!(
                                "{} of {} decoded, {} errors",
                                r.pictures,
                                outs.len(),
                                r.errors
                            ),
                        )
                    };
                    chk(&format!("{item}: decodes ({name})"), status, &note);
                    if complete && other_ok.is_none() {
                        other_ok = Some((y, uv));
                    }
                }
                Err(e) => chk(&format!("{item}: decodes ({name})"), "FAIL", &e),
            }
        }
        if let Some(path) = &c.dump {
            let mut raw = Vec::new();
            for o in outs {
                raw.extend_from_slice(&o.data);
            }
            match std::fs::write(path, &raw) {
                Ok(()) => println!(
                    "  stream saved as {} ({} bytes): please send it along with the log",
                    path.display(),
                    raw.len()
                ),
                Err(e) => println!("  could not save the stream: {e}"),
            }
        }
    }
    // Usable when some decoder takes the whole stream with a sane picture.
    let decodable = match &other_ok {
        _ if openh264_ok => Some(py.avg),
        Some((y, _)) => Some(y.avg),
        None => None,
    };

    // Bitstream facts.
    let facts = stream_facts(outs);
    println!(
        "  SPS: {}",
        if facts.profiles.is_empty() {
            "none found".into()
        } else {
            facts.profiles.join("; ")
        }
    );
    println!(
        "  PPS entropy coding: {}; B-slices: {}; IDRs without SPS: {}; SPS sizes: {}",
        match facts.cabac {
            Some(true) => "CABAC",
            Some(false) => "CAVLC",
            None => "unknown",
        },
        facts.b_slices,
        facts.idr_without_sps,
        facts
            .sps_sizes
            .iter()
            .map(|s| format!("{}x{}", s.width, s.height))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let wanted = if c.kind == Kind::Switch {
        vec![r, Resolution::new(1280, 720)]
    } else {
        vec![r]
    };
    let profile_status = match (c.profile, &facts.first_profile) {
        (_, None) => ("FAIL", "no SPS in the stream".to_string()),
        (H264Profile::Main, Some(p)) if p.profile_idc == 77 => match facts.cabac {
            Some(true) => ("OK", "Main with CABAC".to_string()),
            _ => ("WARN", "Main but CAVLC (CABAC not used)".to_string()),
        },
        (H264Profile::ConstrainedBaseline, Some(p)) if p.profile_idc == 66 => {
            if p.constraint_flags & 0x40 != 0 {
                ("OK", "Constrained Baseline".to_string())
            } else {
                (
                    "WARN",
                    "Baseline without constraint_set1 (not flagged Constrained)".to_string(),
                )
            }
        }
        (_, Some(p)) => ("FAIL", format!("asked {:?}, got {}", c.profile, p.name())),
    };
    chk(
        &format!("{item}: profile"),
        profile_status.0,
        &profile_status.1,
    );
    let size_ok = wanted.iter().all(|w| facts.sps_sizes.contains(w));
    let ok = facts.b_slices == 0 && facts.idr_without_sps == 0 && size_ok;
    chk(
        &format!("{item}: stream rules"),
        if ok { "OK" } else { "FAIL" },
        &format!(
            "B-slices {}, IDRs without SPS {}, SPS size {}",
            facts.b_slices,
            facts.idr_without_sps,
            if size_ok { "matches" } else { "WRONG" }
        ),
    );

    // Keyframes.
    let idrs: Vec<u32> = outs
        .iter()
        .filter(|o| o.keyframe)
        .map(|o| o.index)
        .collect();
    let shown: Vec<String> = idrs.iter().take(40).map(u32::to_string).collect();
    println!(
        "  IDR frames: {}{}",
        shown.join(", "),
        if idrs.len() > 40 { ", ..." } else { "" }
    );
    let interval = config.keyframe_interval_frames();
    let indices: Vec<u32> = outs.iter().map(|o| o.index).collect();
    let mut adjacent = Vec::new();
    for pair in outs.windows(2) {
        if pair[0].keyframe && pair[1].keyframe && pair[0].resolution == pair[1].resolution {
            adjacent.push(format!("{}+{}", pair[0].index, pair[1].index));
        }
    }
    let first_is_idr = outs.first().is_some_and(|o| o.keyframe);
    // Longest stretch without an IDR, per resolution segment.
    let mut longest = 0u32;
    let mut last_idr: Option<u32> = None;
    let mut last_res = None;
    for o in outs.iter() {
        if last_res != Some(o.resolution) {
            last_idr = None;
            last_res = Some(o.resolution);
        }
        if o.keyframe {
            if let Some(l) = last_idr {
                longest = longest.max(o.index - l);
            }
            last_idr = Some(o.index);
        }
    }
    let tail = last_idr.map_or(0, |l| indices.last().copied().unwrap_or(l) - l);
    longest = longest.max(tail);
    let periodic_ok = first_is_idr && longest <= interval + 1;
    chk(
        &format!("{item}: periodic keyframes"),
        if periodic_ok { "OK" } else { "FAIL" },
        &format!(
            "first frame IDR {first_is_idr}, longest gap {longest} frames (interval {interval})"
        ),
    );
    if c.kind == Kind::Matrix {
        let mut notes = Vec::new();
        let mut ok = true;
        for (asked, expect) in [(r0, r0), (r1, r1), (r1 + 1, r1 + 2)] {
            let got = idrs.iter().find(|&&k| k >= asked).copied();
            let hit = got == Some(expect) || (asked != r1 + 1 && got == Some(asked + 1));
            if !hit {
                ok = false;
            }
            notes.push(format!(
                "asked at {asked} -> IDR at {}",
                got.map_or("never".into(), |g| g.to_string())
            ));
        }
        chk(
            &format!("{item}: requested keyframes"),
            if ok { "OK" } else { "FAIL" },
            &notes.join("; "),
        );
        // What the encoder's own schedule does after a forced IDR.
        let after = idrs.iter().find(|&&k| k > r0 && k < r1).copied();
        let gop = match after {
            Some(k) if k == 2 * f => {
                "keeps its own schedule (periodic IDR right after the forced one)".to_string()
            }
            Some(k) => format!("next IDR at {k}"),
            None => "restarts its keyframe period from the forced IDR".to_string(),
        };
        println!("  after the IDR asked at frame {r0}: encoder {gop}");
    }
    chk(
        &format!("{item}: no two IDRs in a row"),
        if adjacent.is_empty() { "OK" } else { "FAIL" },
        &if adjacent.is_empty() {
            "none".to_string()
        } else {
            format!("adjacent IDRs at {}", adjacent.join(", "))
        },
    );

    // Bitrate.
    if c.kind == Kind::Matrix {
        let rate_in = |from: u32, to: u32| {
            let bytes: usize = outs
                .iter()
                .filter(|o| o.index >= from && o.index < to)
                .map(|o| o.data.len())
                .sum();
            bytes as f64 * 8.0 / (f64::from(to - from) / f64::from(fps))
        };
        let target = f64::from(config.bitrate_bps);
        let a = rate_in(f / 4, f * 7 / 4);
        let b = rate_in(f * 9 / 4, f * 13 / 4);
        let ratio_a = a / target;
        println!(
            "  bitrate: {} asked, {} measured ({:.0}%) from 0.25 s to 1.75 s",
            mbit(target),
            mbit(a),
            ratio_a * 100.0
        );
        let (status, note) = if ratio_a > 1.3 {
            (
                "FAIL",
                format!("{:.0}% of target: overshoots", ratio_a * 100.0),
            )
        } else if ratio_a > 1.15 {
            ("WARN", format!("{:.0}% of target", ratio_a * 100.0))
        } else if ratio_a < 0.5 {
            (
                "INFO",
                format!("{:.0}% of target: content needed less", ratio_a * 100.0),
            )
        } else {
            ("OK", format!("{:.0}% of target", ratio_a * 100.0))
        };
        chk(&format!("{item}: bitrate"), status, &note);
        if let Some((result, ms)) = &seg.bitrate_change {
            let new = target / 2.0;
            println!(
                "  bitrate change to {} at 1.75 s: {} in {ms:.2} ms; measured {} ({:.0}%) from 2.25 s to 3.25 s",
                mbit(new),
                match result {
                    Ok(()) => "accepted".to_string(),
                    Err(e) => format!("refused, {e}"),
                },
                mbit(b),
                b / new * 100.0
            );
            let (status, note) = match result {
                Err(e) => ("FAIL", format!("set_bitrate refused: {e}")),
                Ok(()) if b <= new * 1.2 => {
                    ("OK", format!("{:.0}% of the new target", b / new * 100.0))
                }
                Ok(()) if a < new => (
                    "WARN",
                    "inconclusive: content stayed below the new target".to_string(),
                ),
                Ok(()) => (
                    "FAIL",
                    format!("still {:.0}% of the new target", b / new * 100.0),
                ),
            };
            chk(
                &format!("{item}: bitrate change while running"),
                status,
                &note,
            );
        }
    }

    if let Some(result) = switch_ok {
        let (status, note) = match result {
            Ok((n, 0)) if n > 0 => ("OK", format!("new encoder at 1280x720 gave {n} frames")),
            Ok((n, e)) => ("FAIL", format!("{n} frames, {e} errors at 1280x720")),
            Err(e) => ("FAIL", format!("reopen at 1280x720 failed: {e}")),
        };
        chk(&format!("{item}: reopen at a new size"), status, &note);
    }

    if c.kind == Kind::Probe {
        let ok = seg.errors.is_empty() && decodable.is_some_and(|y| y >= 25.0);
        println!(
            "@probe\t{}\t{}\t{}\t{:.3}\t{:.3}",
            c.target,
            c.mode.as_deref().unwrap_or("-"),
            u8::from(ok),
            s_all.p95,
            s_all.avg
        );
    }

    if let Some(path) = &c.save {
        let mut stream = Stream::new(fps);
        for o in outs {
            stream.records.push(Record {
                index: o.index,
                resolution: o.resolution,
                data: o.data.clone(),
            });
        }
        match stream.save(path) {
            Ok(()) => println!("@stream\t{}\t{subject} {item}", path.display()),
            Err(e) => println!("  could not save the stream: {e}"),
        }
    }
}

/// Decoders to try when openh264 refuses an encoder's stream: Microsoft's
/// software decoder and, for a hardware encoder, DXVA on the same GPU.
fn other_decoders(target: &str) -> Vec<(String, String)> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let mut v = vec![(
        "mf-sw".to_string(),
        "Microsoft decoder, software".to_string(),
    )];
    if let Some(luid) = target
        .strip_prefix("mf-hw:")
        .and_then(|rest| rest.split(':').next())
    {
        v.push((
            format!("mf-dxva:{luid}"),
            "Microsoft decoder, DXVA on the same GPU".to_string(),
        ));
    }
    v
}

/// openh264 streams for the decoders: 1080p60, and 1080p60 then 720p60.
pub fn run_sw_streams(dir: &std::path::Path) {
    let make = |name: &str, parts: &[(Resolution, u32)]| {
        let mut stream = Stream::new(60);
        let mut base = 0;
        for &(r, frames) in parts {
            let preset = preset_for(r);
            let config = EncoderConfig {
                resolution: r,
                frame_rate: FrameRate::Fps60,
                bitrate_bps: bitrate_range(preset, FrameRate::Fps60).default_bps,
                keyframe_interval: Duration::from_secs(1),
                profile: H264Profile::ConstrainedBaseline,
            };
            let mut enc = match SoftwareEncoder::new(&config) {
                Ok(e) => e,
                Err(e) => {
                    println!("  openh264 encoder: {e}");
                    return;
                }
            };
            let pattern = Pattern::new(r, 60);
            for i in 0..frames {
                if let Ok(Some(out)) = enc.encode(&pattern.frame(i), ts_of(i, 60)) {
                    stream.records.push(Record {
                        index: i,
                        resolution: r,
                        data: out.data,
                    });
                }
            }
            base += frames;
        }
        let _ = base;
        let path = dir.join(name);
        match stream.save(&path) {
            Ok(()) => println!(
                "@stream\t{}\topenh264 {}",
                path.display(),
                parts
                    .iter()
                    .map(|(r, n)| format!("{}x{} 60 ({n} frames)", r.width, r.height))
                    .collect::<Vec<_>>()
                    .join(" then ")
            ),
            Err(e) => println!("  could not save {name}: {e}"),
        }
    };
    make(
        "openh264-1080p60.v6s",
        &[(Resolution::new(1920, 1080), 120)],
    );
    make(
        "openh264-switch.v6s",
        &[
            (Resolution::new(1920, 1080), 60),
            (Resolution::new(1280, 720), 60),
        ],
    );
}

pub fn run_decode(spec: &str, subject: &str, stream_path: &std::path::Path, stream_label: &str) {
    let item = stream_label;
    println!("--- {subject} | {item}");
    let stream = match Stream::load(stream_path) {
        Ok(s) => s,
        Err(e) => {
            check(
                subject,
                &format!("{item}: stream"),
                "FAIL",
                &format!("cannot read: {e}"),
            );
            return;
        }
    };
    let (mut dec, setup) = match Dec::open(spec) {
        Ok(v) => v,
        Err(e) => {
            check(subject, &format!("{item}: open"), "FAIL", &e);
            return;
        }
    };
    for line in setup {
        println!("  {line}");
    }
    let mut reference = if spec == "openh264" {
        None
    } else {
        SoftwareDecoder::new().ok()
    };
    let fps = stream.fps.max(1);
    let mut patterns: HashMap<Resolution, Pattern> = HashMap::new();
    let mut got: VecDeque<(usize, YuvFrame)> = VecDeque::new();
    let mut refs: VecDeque<(usize, YuvFrame)> = VecDeque::new();
    let (mut key_ms, mut other_ms, mut copy_ms) = (Vec::new(), Vec::new(), Vec::new());
    let mut errors = Vec::new();
    let (mut pictures, mut dxva_yes, mut dxva_no) = (0u32, 0u32, 0u32);
    let (mut worst_diff, mut compared, mut wrong_size, mut max_lag) = (0u8, 0u32, 0u32, 0usize);
    let (mut psnr_y, mut psnr_uv) = (Vec::new(), Vec::new());
    let sizes: Vec<Resolution> = {
        let mut v: Vec<Resolution> = Vec::new();
        for r in &stream.records {
            if !v.contains(&r.resolution) {
                v.push(r.resolution);
            }
        }
        v
    };
    for (n, rec) in stream.records.iter().enumerate() {
        let keyframe = h264::is_idr(&rec.data);
        let t0 = Instant::now();
        let result = dec.decode(&rec.data);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        match result {
            Ok((picture, dxva, copy)) => {
                if let Some(c) = copy {
                    copy_ms.push(c);
                }
                if keyframe {
                    key_ms.push(ms);
                } else {
                    other_ms.push(ms);
                }
                match dxva {
                    Some(true) => dxva_yes += 1,
                    Some(false) => dxva_no += 1,
                    None => {}
                }
                if let Some(p) = picture {
                    pictures += 1;
                    got.push_back((n, p));
                }
            }
            Err(e) => {
                if errors.len() < 3 {
                    println!("  decode error at access unit {n}: {e}");
                }
                errors.push(e.to_string());
            }
        }
        match reference.as_mut() {
            Some(r) => {
                if let Ok(Some(p)) = r.decode(&rec.data) {
                    refs.push_back((n, p));
                }
            }
            None => {
                // The decoder is openh264 itself: its own order is the reference.
                if let Some((m, p)) = got.back() {
                    if *m == n {
                        refs.push_back((n, p.clone()));
                    }
                }
            }
        }
        while !got.is_empty() && !refs.is_empty() {
            let (gn, gp) = got.pop_front().unwrap();
            let (rn, rp) = refs.pop_front().unwrap();
            max_lag = max_lag.max(gn.saturating_sub(rn));
            compared += 1;
            let source_rec = &stream.records[rn];
            if gp.resolution() != source_rec.resolution {
                wrong_size += 1;
                continue;
            }
            if let Some(d) = max_diff(&gp, &rp) {
                worst_diff = worst_diff.max(d);
            } else {
                wrong_size += 1;
            }
            let pattern = patterns
                .entry(source_rec.resolution)
                .or_insert_with(|| Pattern::new(source_rec.resolution, fps));
            if let Some((y, uv)) = psnr_frames(&gp, &pattern.frame(source_rec.index)) {
                psnr_y.push(y);
                psnr_uv.push(uv);
            }
        }
    }
    let total = stream.records.len();
    let k = Summary::of(&key_ms);
    let o = Summary::of(&other_ms);
    println!(
        "  {total} access units, {pictures} pictures, {} errors, compared {compared}, wrong size {wrong_size}, most access units behind openh264 {max_lag}",
        errors.len()
    );
    println!("  decode time, keyframes: {}", k.ms());
    println!("  decode time, other frames: {}", o.ms());
    if !copy_ms.is_empty() {
        println!(
            "  of which copying pictures to system memory: {}",
            Summary::of(&copy_ms).ms()
        );
    }
    if let Some(line) = dec.surface_line() {
        println!("  {line}");
    }
    let py = Summary::of(&psnr_y);
    let puv = Summary::of(&psnr_uv);
    println!(
        "  vs source: PSNR Y avg {:.2} dB min {:.2} dB, UV avg {:.2} dB; largest difference from openh264: {worst_diff}",
        py.avg, py.min, puv.avg
    );
    if dxva_yes + dxva_no > 0 {
        println!("  pictures from GPU textures: {dxva_yes}, from system memory: {dxva_no}");
    }

    let (status, note) =
        if errors.is_empty() && pictures as usize + max_lag >= total && pictures > 0 {
            (
                "OK",
                format!("{pictures} pictures from {total} access units, no errors"),
            )
        } else {
            (
                "FAIL",
                format!(
                    "{pictures} pictures from {total}, {} errors{}",
                    errors.len(),
                    errors.first().map_or(String::new(), |e| format!(": {e}"))
                ),
            )
        };
    check(subject, &format!("{item}: decodes"), status, &note);
    if spec != "openh264" {
        let (status, note) = if compared == 0 {
            ("FAIL", "nothing to compare".to_string())
        } else if wrong_size > 0 {
            ("FAIL", format!("{wrong_size} pictures of the wrong size"))
        } else if worst_diff == 0 {
            ("OK", "bit-exact".to_string())
        } else if worst_diff <= 3 {
            ("WARN", format!("differs by up to {worst_diff}"))
        } else {
            (
                "FAIL",
                format!("differs by up to {worst_diff}: picture read back wrongly?"),
            )
        };
        check(
            subject,
            &format!("{item}: same pictures as openh264"),
            status,
            &note,
        );
        let (status, note) = match max_lag {
            0 => ("OK", "each picture out of its own access unit".to_string()),
            n => ("WARN", format!("pictures up to {n} access units late")),
        };
        check(subject, &format!("{item}: decoder delay"), status, &note);
    }
    if spec.starts_with("mf-dxva") {
        let (status, note) = if dxva_yes > 0 && dxva_no == 0 {
            ("OK", "every picture came from the GPU decoder".to_string())
        } else {
            (
                "FAIL",
                format!("{dxva_no} pictures from software (DXVA not used)"),
            )
        };
        check(
            subject,
            &format!("{item}: hardware decoding"),
            status,
            &note,
        );
    }
    let budget = 1000.0 / f64::from(fps);
    let all = Summary::of(&[key_ms.clone(), other_ms.clone()].concat());
    let (status, note) = if all.p95 <= budget / 2.0 {
        (
            "OK",
            format!("p95 {:.2} ms, keyframes avg {:.2} ms", all.p95, k.avg),
        )
    } else if all.p95 <= budget {
        (
            "WARN",
            format!(
                "p95 {:.2} ms is over half the {budget:.1} ms frame time",
                all.p95
            ),
        )
    } else {
        (
            "FAIL",
            format!("p95 {:.2} ms over the {budget:.1} ms frame time", all.p95),
        )
    };
    check(subject, &format!("{item}: decode time"), status, &note);
    if sizes.len() > 1 {
        check(
            subject,
            &format!("{item}: follows the resolution change"),
            if wrong_size == 0 && errors.is_empty() {
                "OK"
            } else {
                "FAIL"
            },
            &format!(
                "sizes {}",
                sizes
                    .iter()
                    .map(|s| format!("{}x{}", s.width, s.height))
                    .collect::<Vec<_>>()
                    .join(" -> ")
            ),
        );
    }
}

/// Lists Media Foundation's H.264 transforms (Windows) as log lines and
/// `@encoder` / `@decoder` records.
pub fn run_inventory() {
    #[cfg(windows)]
    {
        use v6cast_media::mf;
        let adapters = match mf::adapters() {
            Ok(a) => a,
            Err(e) => {
                println!("  DXGI adapters: {e}");
                Vec::new()
            }
        };
        for (kind, title) in [
            (mf::TransformKind::Encoder, "encoders"),
            (mf::TransformKind::Decoder, "decoders"),
        ] {
            println!("== Media Foundation H.264 {title}");
            let mut checked: Vec<&mf::Adapter> = Vec::new();
            for a in adapters.iter().filter(|a| !a.software) {
                if let Some(first) = checked.iter().find(|b| same_card(a, b)) {
                    println!(
                        "{}: same card as {} (a second DXGI entry for it); not checked again",
                        a.label(),
                        first.label()
                    );
                    continue;
                }
                checked.push(a);
                match mf::transforms(kind, mf::Scope::Adapter(a)) {
                    Ok(listed) => {
                        // Some drivers register the same transform twice.
                        let mut list: Vec<mf::TransformInfo> = Vec::new();
                        for t in listed {
                            if list.iter().any(|u| u.clsid == t.clsid) {
                                println!(
                                    "  ({} is listed more than once for this GPU; checked once)",
                                    t.name
                                );
                            } else {
                                list.push(t);
                            }
                        }
                        println!(
                            "{}: {} hardware {title}{}",
                            a.label(),
                            list.len(),
                            list.first()
                                .and_then(|t| t.luid_attribute)
                                .map_or(String::new(), |h| format!(
                                    " (adapter LUID passed as {h})"
                                ))
                        );
                        for t in &list {
                            print_transform(t);
                            if kind == mf::TransformKind::Encoder {
                                println!(
                                    "@encoder\tmf-hw:{:x}:{:?}\t{} / {}",
                                    a.luid,
                                    t.clsid,
                                    a.label(),
                                    t.name
                                );
                            }
                        }
                    }
                    Err(e) => println!("{}: listing failed: {e}", a.label()),
                }
                if kind == mf::TransformKind::Decoder {
                    if a.vendor_id == 0x1414 {
                        // Microsoft Basic Render Driver: no video decode
                        // hardware, D3D11 refuses a video device on it.
                        println!(
                            "{}: Microsoft adapter without video hardware, no DXVA check",
                            a.label()
                        );
                    } else {
                        println!(
                            "@decoder\tmf-dxva:{:x}\t{} (Microsoft decoder, DXVA)",
                            a.luid,
                            a.label()
                        );
                    }
                }
            }
            match mf::transforms(kind, mf::Scope::Software) {
                Ok(list) => {
                    println!("software (synchronous): {} {title}", list.len());
                    for t in &list {
                        print_transform(t);
                    }
                    if kind == mf::TransformKind::Encoder {
                        if let Some(t) = list.iter().find(|t| !t.hardware) {
                            println!(
                                "@encoder\tmf-sw:{:?}\tMicrosoft software / {}",
                                t.clsid, t.name
                            );
                        }
                    }
                }
                Err(e) => println!("software {title}: listing failed: {e}"),
            }
            match mf::transforms(kind, mf::Scope::All) {
                Ok(list) => {
                    println!(
                        "everything registered (MFTEnumEx, all flags): {}",
                        list.len()
                    );
                    for t in &list {
                        println!(
                            "  - {} [{}{}] vendor {}",
                            t.name,
                            if t.hardware { "hardware" } else { "software" },
                            if t.asynchronous { ", async" } else { "" },
                            t.vendor.as_deref().unwrap_or("-")
                        );
                    }
                }
                Err(e) => println!("all {title}: listing failed: {e}"),
            }
        }
        println!("@decoder\tmf-sw\tMicrosoft decoder, software");
    }
    #[cfg(not(windows))]
    println!("== Media Foundation: Windows only; only openh264 is checked on this system");
    println!("@decoder\topenh264\topenh264 (software)");
}

/// Two DXGI entries for one physical card: same PCI ids, revision and
/// memory. (Two identical cards would look the same; then only the first is
/// checked, which the log says.)
#[cfg(windows)]
pub fn same_card(a: &v6cast_media::mf::Adapter, b: &v6cast_media::mf::Adapter) -> bool {
    (
        a.vendor_id,
        a.device_id,
        a.subsys_id,
        a.revision,
        a.dedicated_video_memory,
    ) == (
        b.vendor_id,
        b.device_id,
        b.subsys_id,
        b.revision,
        b.dedicated_video_memory,
    )
}

#[cfg(windows)]
fn print_transform(t: &v6cast_media::mf::TransformInfo) {
    println!(
        "  - {}: {}{}, clsid {}, vendor {}, flags 0x{:X}",
        t.name,
        if t.hardware { "hardware" } else { "software" },
        if t.asynchronous { ", async" } else { ", sync" },
        t.clsid_text(),
        t.vendor.as_deref().unwrap_or("-"),
        t.flags
    );
    println!(
        "    inputs: {}; outputs: {}{}",
        if t.input_types.is_empty() {
            "-".into()
        } else {
            t.input_types.join(" ")
        },
        if t.output_types.is_empty() {
            "-".into()
        } else {
            t.output_types.join(" ")
        },
        t.hardware_url
            .as_ref()
            .map_or(String::new(), |u| format!("; url {u}"))
    );
}
