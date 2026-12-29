//! The audio check: a few seconds of the system's audio, as the host takes it
//! for a monitor, through the Opus encoder; and whether this Windows can take
//! a window's own audio (process loopback, tried on this program itself with
//! a quiet tone it plays).
//!
//! No device or application name reaches the log.

use std::time::{Duration, Instant};

use v6cast_media::audio::opus::OpusEncoder;
use v6cast_media::audio::playback::{AudioPlayer, PlayoutSource};
use v6cast_media::audio::{
    AudioCapture, AudioPlan, SilentReason, WindowIdentity, CHANNELS, SAMPLE_RATE,
};
use v6cast_media::capture::{CaptureSource, MediaEpoch};

use crate::cases::check;

/// Average Opus encoding time per 10 ms frame under which audio takes under
/// a tenth of one core (a 4-core Xeon VM measured 369 us, under 4 %).
const ENCODE_OK_US: f64 = 1000.0;

/// How long the tone of the window audio check plays.
const TONE_SECONDS: f64 = 1.5;
/// The tone's level: quiet (-26 dBFS), a 440 Hz beep.
const TONE_LEVEL: f32 = 0.05;
/// The lowest peak that counts as the tone coming back (-40 dBFS).
const TONE_HEARD: f32 = 0.01;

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

/// Tries process loopback on this program, then plays a quiet tone for a
/// moment: the tone coming back through the loopback shows that a shared
/// window's own audio arrives, not only that Windows opens the stream. That
/// matters on Windows 10 before build 20348, the first that Microsoft
/// documents for process loopback.
fn process_loopback(chk: &impl Fn(&str, &str, &str)) {
    let me = WindowIdentity {
        process_id: Some(std::process::id()),
        app_id: None,
    };
    let audio = AudioCapture::start_with_epoch(CaptureSource::Window, Some(&me), MediaEpoch::now());
    match audio.plan() {
        AudioPlan::Process { .. } => chk("window audio", "OK", "process loopback opened"),
        AudioPlan::Silent(SilentReason::NeedsNewerWindows) => {
            chk(
                "window audio",
                "INFO",
                "not on this Windows (needs Windows 10 version 2004 or later): a shared window sends the whole system's audio",
            );
            return;
        }
        AudioPlan::Silent(reason) => {
            chk("window audio", "FAIL", &reason.to_string());
            return;
        }
        _ => {
            chk("window audio", "INFO", "taken another way on this system");
            return;
        }
    }
    let player = match AudioPlayer::start(Box::new(Tone::default())) {
        Ok(player) => player,
        Err(e) => {
            chk(
                "window audio tone",
                "INFO",
                &format!("no tone could play ({e}), so whether a window's own audio arrives is not known"),
            );
            return;
        }
    };
    // The tone stops when the player drops, at the end of this block.
    let (samples, peak) = {
        let _player = player;
        let until = Instant::now() + Duration::from_secs_f64(TONE_SECONDS);
        let (mut samples, mut peak) = (0usize, 0f32);
        while Instant::now() < until {
            if let Some(chunk) = audio.recv_timeout(Duration::from_millis(50)) {
                samples += chunk.samples.len() / CHANNELS as usize;
                peak = chunk.samples.iter().fold(peak, |p, s| p.max(s.abs()));
            }
        }
        (samples, peak)
    };
    let seconds = samples as f64 / f64::from(SAMPLE_RATE);
    if peak >= TONE_HEARD {
        chk(
            "window audio tone",
            "OK",
            &format!(
                "the tone this program played came back: {seconds:.2} s of audio, peak {:.0} dBFS; a shared window sends its own application's audio",
                20.0 * peak.log10()
            ),
        );
    } else if samples > 0 {
        chk(
            "window audio tone",
            "FAIL",
            &format!("{seconds:.2} s of audio came back without the tone: a shared window would send silence"),
        );
    } else {
        chk(
            "window audio tone",
            "FAIL",
            "nothing came back while the tone played: a shared window would send silence",
        );
    }
}

/// A quiet 440 Hz tone, faded in and out over 20 ms so it starts and ends
/// without a click.
#[derive(Default)]
struct Tone {
    frame: u64,
}

impl PlayoutSource for Tone {
    fn fill(&mut self, out: &mut [f32]) {
        let rate = f64::from(SAMPLE_RATE);
        let fade = rate * 0.020;
        let length = rate * TONE_SECONDS;
        for pair in out.as_chunks_mut::<{ CHANNELS as usize }>().0 {
            let t = self.frame as f64;
            let envelope = (t / fade).min((length - t) / fade).clamp(0.0, 1.0);
            let value = (2.0 * std::f64::consts::PI * 440.0 * t / rate).sin() * envelope;
            pair.fill(value as f32 * TONE_LEVEL);
            self.frame += 1;
        }
    }
}
