//! The screen capture check: a few seconds of the primary monitor with each
//! Windows capture method, as the host captures it (limited to 60 fps).
//!
//! Only the monitor's device name (`\\.\DISPLAY1`) reaches the log, never a
//! window title.

use std::time::{Duration, Instant};

use v6cast_media::capture::{
    list_sources, CaptureError, CaptureRequest, CaptureSource, OutputSize, ScreenCapture,
};
use v6cast_media::{Alignment, FrameRate};

use crate::cases::check;

/// What the checks call a method.
pub fn method_name(method: &str) -> &'static str {
    if method == "wgc" {
        "Windows Graphics Capture"
    } else {
        "Desktop Duplication"
    }
}

/// Luma at or under this is black (limited range starts at 16).
const BLACK: u8 = 17;
/// Average conversion time (with the GPU copy) under which 60 fps leaves
/// half of the frame time to the encoder.
const CONVERT_OK_MS: f64 = 1000.0 / 60.0 / 2.0;
/// Frames a second the 60 fps limit may let through (it aims at 64).
const LIMIT_OK_FPS: f64 = 70.0;

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

pub fn run_capture(method: &str, subject: &str, seconds: f64) {
    let chk = |item: &str, status: &str, note: &str| check(subject, item, status, note);
    let list = match list_sources() {
        Ok(list) => list,
        Err(e) => {
            chk("start", "INFO", &format!("no screen capture here: {e}"));
            return;
        }
    };
    let Some(monitor) = list
        .iter()
        .find(|e| e.kind == CaptureSource::Monitor)
        .cloned()
    else {
        chk("start", "FAIL", "no monitor found");
        return;
    };
    println!(
        "  monitor {}{}{}",
        monitor.name,
        monitor
            .size
            .map_or(String::new(), |s| format!(" {}x{}", s.width, s.height)),
        if monitor.primary { ", primary" } else { "" }
    );
    let mut request =
        CaptureRequest::new(CaptureSource::Monitor, OutputSize::Native(Alignment::Two));
    request.source_id = Some(monitor.id);
    request.force_graphics_capture = method == "wgc";
    let opening = Instant::now();
    let capture = match ScreenCapture::start(request) {
        Ok(c) => c,
        Err(e) => {
            chk("start", "FAIL", &e.to_string());
            return;
        }
    };
    let opened = ms(opening.elapsed());
    let info = capture.info().clone();
    println!(
        "  method {}, started in {opened:.0} ms, border: {}",
        info.method,
        match info.border {
            Some(true) => "yellow border drawn by Windows",
            Some(false) => "none",
            None => "-",
        }
    );
    if let Some(reason) = &info.fallback_reason {
        println!("  Desktop Duplication failed first: {reason}");
    }
    let wanted = method_name(method);
    if info.method == wanted {
        chk(
            "start",
            "OK",
            &format!("{wanted} started in {opened:.0} ms"),
        );
    } else {
        chk(
            "start",
            "WARN",
            &format!(
                "{} took over from {wanted}: {}",
                info.method,
                info.fallback_reason.as_deref().unwrap_or("-")
            ),
        );
    }

    // The host limits the capture to its frame rate.
    capture.set_max_rate(Some(FrameRate::Fps60));
    let started = Instant::now();
    let deadline = started + Duration::from_secs_f64(seconds);
    let mut frames = 0u32;
    let mut first_size = None;
    let mut last = None;
    let mut stopped = None;
    while Instant::now() < deadline {
        match capture.recv_timeout(Duration::from_millis(100)) {
            Ok(f) => {
                frames += 1;
                first_size.get_or_insert(f.source_size);
                last = Some(f.frame);
            }
            Err(CaptureError::Timeout) => {}
            Err(e) => {
                stopped = Some(e.to_string());
                break;
            }
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    let stats = capture.counters().read();

    if let Some(e) = stopped {
        chk("frames", "FAIL", &format!("the capture stopped: {e}"));
    } else if frames == 0 {
        chk("frames", "FAIL", &format!("no frame in {elapsed:.1} s"));
    } else {
        chk(
            "frames",
            "OK",
            &format!(
                "{frames} frames in {elapsed:.1} s ({:.0}/s; Windows sends one only when the screen \
                 or the pointer changes), {} dropped",
                f64::from(frames) / elapsed,
                stats.dropped
            ),
        );
        let delivered = stats.delivered as f64 / elapsed;
        let sent = stats.converted as f64 / elapsed;
        let note = format!(
            "{sent:.0}/s converted of {delivered:.0}/s delivered by Windows (limit 60 fps)"
        );
        if sent <= LIMIT_OK_FPS {
            chk("rate limit", "OK", &note);
        } else {
            chk(
                "rate limit",
                "WARN",
                &format!("{note}: more than the limit lets through"),
            );
        }
        println!(
            "  capture thread busy {:.0}% of one CPU core (copy and conversion)",
            stats.convert_total.as_secs_f64() / elapsed * 100.0
        );
    }
    if let (Some(got), Some(want)) = (first_size, monitor.size) {
        if got == want {
            chk(
                "size",
                "OK",
                &format!("{}x{}, the monitor's mode", got.width, got.height),
            );
        } else {
            chk(
                "size",
                "WARN",
                &format!(
                    "{}x{} captured, the monitor's mode is {}x{}",
                    got.width, got.height, want.width, want.height
                ),
            );
        }
    }
    if stats.converted > 0 {
        let n = stats.converted as f64;
        let convert = ms(stats.convert_total) / n;
        let copy = ms(stats.copy_total) / n;
        println!(
            "  per frame: GPU copy {copy:.2} ms avg, copy + conversion {convert:.2} ms avg \
             ({} frames converted)",
            stats.converted
        );
        let note = format!("GPU copy + conversion to I420 {convert:.1} ms avg (copy {copy:.1} ms)");
        if convert <= CONVERT_OK_MS {
            chk("capture time", "OK", &note);
        } else {
            chk(
                "capture time",
                "WARN",
                &format!("{note}: over half the 16.7 ms frame time of 60 fps"),
            );
        }
    }
    if let Some(frame) = last {
        let y = frame.y();
        let average = y.iter().map(|&v| u64::from(v)).sum::<u64>() / y.len().max(1) as u64;
        if y.iter().all(|&v| v <= BLACK) {
            chk(
                "picture",
                "WARN",
                "the image is black (protected content, the secure desktop, or a sleeping monitor?)",
            );
        } else {
            chk(
                "picture",
                "OK",
                &format!("the image has content (average luma {average})"),
            );
        }
    }
}
