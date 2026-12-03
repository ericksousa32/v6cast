//! Encoders and decoders named by a spec string, so the parent process can
//! hand a case to a child:
//!
//! * encoders: `openh264`, `mf-hw:<adapter LUID hex>:<CLSID>`, `mf-sw:<CLSID>`,
//!   `auto` (what the programs open: `open_encoder` with the automatic choice)
//! * decoders: `openh264`, `mf-dxva:<adapter LUID hex>`, `mf-sw`

use v6cast_media::codec::software::{SoftwareDecoder, SoftwareEncoder};
use v6cast_media::codec::{
    open_encoder, probe, BackendPreference, CodecError, EncodedFrame, EncoderConfig,
    FallbackEncoder, VideoDecoder, VideoEncoder,
};
use v6cast_media::YuvFrame;

#[cfg(windows)]
use v6cast_media::mf;

#[allow(clippy::large_enum_variant)] // one per process, size does not matter
pub enum Enc {
    Soft(Box<SoftwareEncoder>),
    Auto(Box<FallbackEncoder>),
    #[cfg(windows)]
    Mf(mf::MfEncoder),
}

#[cfg(windows)]
fn adapter_by_luid(luid_hex: &str) -> Result<mf::Adapter, String> {
    let luid =
        u64::from_str_radix(luid_hex, 16).map_err(|e| format!("bad LUID {luid_hex}: {e}"))?;
    mf::adapters()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|a| a.luid == luid)
        .ok_or_else(|| format!("no adapter with LUID {luid_hex}"))
}

#[cfg(windows)]
fn guid(text: &str) -> Result<windows::core::GUID, String> {
    windows::core::GUID::try_from(text.trim_matches(|c| c == '{' || c == '}'))
        .map_err(|e| format!("bad CLSID {text}: {e}"))
}

impl Enc {
    /// Opens `spec`; `mode` is the Media Foundation input mode name.
    /// Returns the encoder and lines describing its setup.
    pub fn open(
        spec: &str,
        mode: Option<&str>,
        config: &EncoderConfig,
    ) -> Result<(Enc, Vec<String>), String> {
        if spec == "openh264" {
            let e = SoftwareEncoder::new(config).map_err(|e| e.to_string())?;
            return Ok((
                Enc::Soft(Box::new(e)),
                vec!["openh264 (software, Constrained Baseline)".into()],
            ));
        }
        if spec == "auto" {
            let backends: Vec<String> = probe()
                .iter()
                .filter(|c| c.encode)
                .map(|c| match &c.device {
                    Some(d) => format!("{} ({d})", c.backend),
                    None => c.backend.to_string(),
                })
                .collect();
            let e = open_encoder(config, BackendPreference::Auto).map_err(|e| e.to_string())?;
            let lines = vec![
                format!(
                    "encoders on this machine, in order: {}",
                    backends.join(", ")
                ),
                format!("automatic choice opened: {}", e.backend()),
            ];
            return Ok((Enc::Auto(Box::new(e)), lines));
        }
        #[cfg(windows)]
        {
            let parts: Vec<&str> = spec.split(':').collect();
            let mut not_primary = None;
            let target = match parts.as_slice() {
                ["mf-hw", luid, clsid] => {
                    let adapter = adapter_by_luid(luid)?;
                    if adapter.index != 0 {
                        not_primary = Some(adapter.label());
                    }
                    mf::EncoderTarget::Hardware {
                        adapter,
                        clsid: guid(clsid)?,
                    }
                }
                ["mf-sw", clsid] => mf::EncoderTarget::Software {
                    clsid: guid(clsid)?,
                },
                _ => return Err(format!("unknown encoder {spec}")),
            };
            let input_mode = match mode {
                Some(m) => {
                    mf::InputMode::parse(m).ok_or_else(|| format!("unknown input mode {m}"))?
                }
                None => mf::InputMode::SystemMemory,
            };
            let options = mf::MfEncoderOptions {
                target,
                input_mode,
                output_wait: std::time::Duration::from_millis(100),
            };
            let e = mf::MfEncoder::open(config, &options).map_err(|e| match &not_primary {
                // Seen with NVIDIA's encoder on a GPU that drives no display
                // next to an AMD primary: activation fails with 0x8000FFFF.
                Some(label) => format!(
                    "{e} ({label} is not the primary adapter: some vendors' encoders only start on the GPU that drives the main display)"
                ),
                None => e.to_string(),
            })?;
            let lines = describe_setup(e.setup());
            Ok((Enc::Mf(e), lines))
        }
        #[cfg(not(windows))]
        {
            let _ = mode;
            Err(format!("encoder {spec} needs Windows"))
        }
    }

    pub fn as_dyn(&mut self) -> &mut dyn VideoEncoder {
        match self {
            Enc::Soft(e) => e.as_mut(),
            Enc::Auto(e) => e.as_mut(),
            #[cfg(windows)]
            Enc::Mf(e) => e,
        }
    }

    pub fn encode(
        &mut self,
        frame: &YuvFrame,
        ts: u64,
    ) -> Result<Option<EncodedFrame>, CodecError> {
        self.as_dyn().encode(frame, ts)
    }

    /// Backend counters worth logging after a run.
    pub fn counter_lines(&self) -> Vec<String> {
        match self {
            Enc::Soft(_) => Vec::new(),
            Enc::Auto(e) => vec![format!(
                "automatic choice at the end: {}{}",
                e.backend(),
                if e.fell_back() {
                    " (switched to software after a hardware failure)"
                } else {
                    ""
                }
            )],
            #[cfg(windows)]
            Enc::Mf(e) => {
                let c = e.counters();
                vec![format!(
                    "backend counters: SPS/PPS added by v6cast {}, IDR without SPS {}, clean-point mismatches {}, not Annex B {}, stream changes {}, force-keyframe errors {}, other events {}, most outputs queued {}, empty returns {}",
                    c.sps_prepended,
                    c.idr_without_sps,
                    c.cleanpoint_mismatch,
                    c.not_annex_b,
                    c.stream_changes,
                    c.force_keyframe_errors,
                    c.other_events,
                    c.max_queued,
                    c.empty_returns
                )]
            }
        }
    }
}

#[cfg(windows)]
fn describe_setup(s: &mf::EncoderSetup) -> Vec<String> {
    let mut lines = vec![format!(
        "transform: {} ({}, {}), clsid {}, vendor {}",
        s.transform.name,
        if s.transform.hardware {
            "hardware"
        } else {
            "software"
        },
        if s.asynchronous { "async" } else { "sync" },
        s.transform.clsid_text(),
        s.transform.vendor.as_deref().unwrap_or("-"),
    )];
    lines.push(format!(
        "input mode {}, D3D11-aware {}, D3D feature level {}, texture bind flags {}, input type from encoder {}, encoder provides output samples {}, opened in {:.1} ms",
        s.input_mode.name(),
        s.d3d11_aware,
        s.d3d_feature_level.as_deref().unwrap_or("-"),
        s.texture_bind_flags.map_or("-".into(), |f| format!("0x{f:X}")),
        s.input_type_from_encoder,
        s.provides_samples,
        s.open_time.as_secs_f64() * 1000.0
    ));
    for set in &s.settings {
        lines.push(format!(
            "setting {} = {}: {}{}",
            set.name,
            set.value,
            match &set.result {
                Ok(()) => "ok".to_string(),
                Err(e) => format!("refused, {e}"),
            },
            set.read_back
                .as_ref()
                .map_or(String::new(), |v| format!(" (reads back {v})"))
        ));
    }
    lines
}

/// What one decode call gave: see [`Dec::decode`].
pub type Decoded = (Option<YuvFrame>, Option<bool>, Option<f64>);

pub enum Dec {
    Soft(SoftwareDecoder),
    #[cfg(windows)]
    Mf(mf::MfDecoder),
}

impl Dec {
    pub fn open(spec: &str) -> Result<(Dec, Vec<String>), String> {
        if spec == "openh264" {
            let d = SoftwareDecoder::new().map_err(|e| e.to_string())?;
            return Ok((Dec::Soft(d), vec!["openh264 (software)".into()]));
        }
        #[cfg(windows)]
        {
            let adapter = if spec == "mf-sw" {
                None
            } else if let Some(luid) = spec.strip_prefix("mf-dxva:") {
                Some(adapter_by_luid(luid)?)
            } else {
                return Err(format!("unknown decoder {spec}"));
            };
            let label = adapter
                .as_ref()
                .map_or("software".to_string(), |a| format!("DXVA on {}", a.label()));
            let d = mf::MfDecoder::open(&mf::MfDecoderOptions { adapter })
                .map_err(|e| e.to_string())?;
            let s = d.setup();
            let lines = vec![format!(
                "Microsoft H.264 decoder MFT, {label}: D3D11-aware {}, device manager {}, D3D feature level {}, low latency {}, AVDecVideoAcceleration_H264 {}, NV12 output at open {}, opened in {:.1} ms",
                s.d3d11_aware,
                match &s.d3d_manager {
                    None => "not used".to_string(),
                    Some(Ok(())) => "accepted".to_string(),
                    Some(Err(e)) => format!("refused, {e}"),
                },
                s.d3d_feature_level.as_deref().unwrap_or("-"),
                match &s.low_latency {
                    Ok(vt) => format!("ok as {vt}"),
                    Err(e) => format!("refused, {e}"),
                },
                s.acceleration.as_deref().unwrap_or("-"),
                match &s.output_at_open {
                    Ok(()) => "ok".to_string(),
                    Err(e) => format!("not yet ({e})"),
                },
                s.open_time.as_secs_f64() * 1000.0
            )];
            Ok((Dec::Mf(d), lines))
        }
        #[cfg(not(windows))]
        Err(format!("decoder {spec} needs Windows"))
    }

    /// The picture, whether it came out of a GPU texture (DXVA), and the
    /// milliseconds spent copying it to system memory (Media Foundation).
    pub fn decode(&mut self, au: &[u8]) -> Result<Decoded, CodecError> {
        match self {
            Dec::Soft(d) => d.decode(au).map(|p| (p, None, None)),
            #[cfg(windows)]
            Dec::Mf(d) => d
                .decode_with_info(au)
                .map(|(p, info)| (p, info.dxva_output, Some(info.copy.as_secs_f64() * 1000.0))),
        }
    }

    /// Details of the decoder's surfaces, after a run.
    pub fn surface_line(&self) -> Option<String> {
        match self {
            Dec::Soft(_) => None,
            #[cfg(windows)]
            Dec::Mf(d) => {
                let i = d.last_info();
                Some(format!(
                    "decoder surfaces {}, pitch {}, stream changes {}",
                    i.surface.map_or("-".into(), |(w, h)| format!("{w}x{h}")),
                    i.pitch.map_or("-".into(), |p| p.to_string()),
                    i.stream_changes
                ))
            }
        }
    }
}
