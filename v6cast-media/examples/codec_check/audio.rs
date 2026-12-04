//! The audio check: a few seconds of the system's audio, as the host takes it
//! for a monitor, through the Opus encoder; and whether this Windows can take
//! a window's own audio (process loopback, tried on this program itself).
//!
//! No device or application name reaches the log.

use std::time::{Duration, Instant};

use v6cast_media::audio::opus::OpusEncoder;
use v6cast_media::audio::{
    AudioCapture, AudioPlan, SilentReason, WindowIdentity, CHANNELS, SAMPLE_RATE,
};
use v6cast_media::capture::{CaptureSource, MediaEpoch};

use crate::cases::check;

/// Average Opus encoding time per 10 ms frame under which audio takes under
/// a tenth of one core (a 4-core Xeon VM measured 369 us, under 4 %).
const ENCODE_OK_US: f64 = 1000.0;

pub fn run_audio(subject: &str, seconds: f64) {
    let chk = |item: &str, status: &str, note: &str| check(subject, item, status, note);
    system_loopback(&chk, seconds);
    process_loopback(&chk);
}

fn system_loopback(chk: &impl Fn(&str, &str, &str), seconds: f64) {
    let audio = AudioCapture::start_system(MediaEpoch::now());
    match audio.plan() {
        AudioPlan::Silent(SilentReason::NoSink) => {
            chk("system audio", "INFO", "no output device to capture");
            return;
        }
        AudioPlan::Silent(reason) => {
            chk("system audio", "FAIL", &reason.to_string());
            return;
        }
        _ => chk("system audio", "OK", "the loopback opened"),
    }
    let mut encoder = match OpusEncoder::new(128_000) {
        Ok(encoder) => encoder,
        Err(e) => {
            chk("opus", "FAIL", &e.to_string());
            return;
        }
    };
    let started = Instant::now();
    let until = started + Duration::from_secs_f64(seconds);
    let (mut samples, mut chunks, mut peak) = (0usize, 0u32, 0f32);
    let (mut packets, mut bytes, mut silent) = (0u32, 0usize, 0u32);
    let mut encode_time = Duration::ZERO;
    let mut backwards = 0u32;
    let mut last_ts = None;
    while Instant::now() < until {
        let Some(chunk) = audio.recv_timeout(Duration::from_millis(50)) else {
            continue;
        };
        chunks += 1;
        samples += chunk.samples.len() / CHANNELS as usize;
        peak = chunk.samples.iter().fold(peak, |p, s| p.max(s.abs()));
        if last_ts.is_some_and(|last| chunk.timestamp_us <= last) {
            backwards += 1;
        }
        last_ts = Some(chunk.timestamp_us);
        let t = Instant::now();
        match encoder.push(&chunk.samples, chunk.timestamp_us) {
            Ok(out) => {
                for p in out {
                    packets += 1;
                    bytes += p.data.len();
                    silent += u32::from(p.silent);
                }
            }
            Err(e) => {
                chk("opus", "FAIL", &e.to_string());
                return;
            }
        }
        encode_time += t.elapsed();
    }
    let elapsed = started.elapsed().as_secs_f64();
    let audio_seconds = samples as f64 / f64::from(SAMPLE_RATE);
    if chunks == 0 {
        chk(
            "system audio",
            "INFO",
            "nothing played meanwhile (a loopback sends nothing while the device is quiet); play some sound and run it again",
        );
        return;
    }
    let level = if peak > 0.0 {
        format!("peak {:.0} dBFS", 20.0 * peak.log10())
    } else {
        "digital silence".to_string()
    };
    chk(
        "captured",
        "INFO",
        &format!("{audio_seconds:.2} s of audio in {elapsed:.1} s, {chunks} chunks, {level}"),
    );
    chk(
        "timestamps",
        if backwards == 0 { "OK" } else { "FAIL" },
        &format!("{backwards} chunks not after the one before"),
    );
    if packets > 0 {
        let per_frame_us = encode_time.as_secs_f64() * 1e6 / f64::from(packets);
        let kbit = bytes as f64 * 8.0 / (f64::from(packets) * 0.010) / 1000.0;
        chk(
            "opus",
            if per_frame_us <= ENCODE_OK_US { "OK" } else { "WARN" },
            &format!(
                "{packets} frames of 10 ms ({silent} silent), {kbit:.0} kbit/s while sending, {per_frame_us:.0} us each to encode"
            ),
        );
    }
}

/// Tries process loopback on this program: it plays nothing, but whether
/// Windows opens the stream says whether a shared window's audio can be
/// taken on this machine.
fn process_loopback(chk: &impl Fn(&str, &str, &str)) {
    let me = WindowIdentity {
        process_id: Some(std::process::id()),
        app_id: None,
    };
    let audio = AudioCapture::start_with_epoch(CaptureSource::Window, Some(&me), MediaEpoch::now());
    match audio.plan() {
        AudioPlan::Process { .. } => chk(
            "window audio",
            "OK",
            "process loopback available: a shared window sends its own application's audio",
        ),
        AudioPlan::Silent(SilentReason::NeedsNewerWindows) => chk(
            "window audio",
            "INFO",
            "not on this Windows (needs Windows 11 or Windows 10 build 20348+): a shared window is sent without audio, or with the whole system's audio if asked",
        ),
        AudioPlan::Silent(reason) => chk("window audio", "FAIL", &reason.to_string()),
        _ => chk("window audio", "INFO", "taken another way on this system"),
    }
}
