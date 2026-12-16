//! Argument helpers shared by the `host` and `view` programs.

#![allow(dead_code)]

use v6cast_net::{GroupToken, SocketBuffers, MIN_TOKEN_LEN};
use v6cast_protocol::{AudioConfig, AudioOff, FrameRate, Preset};

/// Environment variable read when `--token` is not given, so the secret
/// stays out of the shell history and the process list.
pub const TOKEN_ENV: &str = "V6CAST_TOKEN";

pub fn preset(name: &str) -> Result<Preset, String> {
    match name {
        "720p" => Ok(Preset::P720),
        "1080p" => Ok(Preset::P1080),
        "1440p" => Ok(Preset::P1440),
        "native" => Ok(Preset::Native),
        other => Err(format!(
            "unknown preset {other} (720p, 1080p, 1440p or native)"
        )),
    }
}

pub fn rate(fps: &str) -> Result<FrameRate, String> {
    match fps {
        "30" => Ok(FrameRate::Fps30),
        "60" => Ok(FrameRate::Fps60),
        other => Err(format!("fps must be 30 or 60, not {other}")),
    }
}

/// `720p 30`, `1080p:60`, `'1440p 60'`: a preset and a frame rate. Quotes,
/// as in the examples of the help text, are ignored.
pub fn profile(text: &str) -> Result<(Preset, FrameRate), String> {
    let mut parts = text.split([' ', ':', '\'', '"']).filter(|p| !p.is_empty());
    let p = preset(parts.next().ok_or("give a preset and a frame rate")?)?;
    let f = rate(parts.next().ok_or("give a frame rate (30 or 60)")?)?;
    Ok((p, f))
}

/// The group token from `--token`, or else from `V6CAST_TOKEN`.
/// `--udp-buffer KB`: the UDP socket buffer to ask for, in bytes (0: the
/// system's).
pub fn udp_buffer(text: &str) -> Result<usize, String> {
    let kb: usize = text
        .parse()
        .map_err(|_| format!("--udp-buffer needs kilobytes, not {text}"))?;
    if kb > 64 * 1024 {
        return Err("--udp-buffer is at most 65536 KB".into());
    }
    Ok(kb * 1024)
}

/// The socket's buffers, for a startup line.
pub fn buffers_line(b: SocketBuffers) -> String {
    format!(
        "UDP socket buffers: receive {} KB, send {} KB",
        b.receive / 1024,
        b.send / 1024
    )
}

pub fn token(arg: Option<String>) -> Result<GroupToken, String> {
    let secret = match arg {
        Some(t) => t,
        None => std::env::var(TOKEN_ENV)
            .map_err(|_| format!("give the group token with --token or {TOKEN_ENV}"))?,
    };
    GroupToken::new(secret.as_bytes())
        .map_err(|_| format!("the group token must have {MIN_TOKEN_LEN} to 255 bytes"))
}

pub fn preset_name(preset: Preset) -> &'static str {
    match preset {
        Preset::P720 => "720p",
        Preset::P1080 => "1080p",
        Preset::P1440 => "1440p",
        Preset::Native => "native",
    }
}

pub fn fps(rate: FrameRate) -> u32 {
    match rate {
        FrameRate::Fps30 => 30,
        FrameRate::Fps60 => 60,
    }
}

pub fn mbits(bytes: u64, seconds: f64) -> f64 {
    if seconds <= 0.0 {
        return 0.0;
    }
    bytes as f64 * 8.0 / seconds / 1e6
}

/// One line on the host's audio, as a viewer is told it.
pub fn audio_line(config: &AudioConfig) -> String {
    match config {
        AudioConfig::Opus(o) => format!(
            "Opus {} kbit/s, {} channels, {} ms frames",
            o.bitrate_bps / 1000,
            o.channels,
            o.frame_us / 1000
        ),
        AudioConfig::Off(reason) => format!("none ({})", audio_off(*reason)),
    }
}

pub fn audio_off(reason: AudioOff) -> &'static str {
    match reason {
        AudioOff::Disabled => "turned off on the host",
        AudioOff::WindowAudioUnavailable => "this window's audio cannot be taken on the host",
        AudioOff::NoDevice => "the host has no audio device",
        AudioOff::NotSupported => "the host's system cannot capture audio",
        AudioOff::Failed => "the host's audio capture failed",
    }
}
