//! Which GPU and which transforms the programs use through Media Foundation.

use std::time::Duration;

use super::inventory::{transforms, Scope, TransformInfo, TransformKind};
use super::system::{adapters, Adapter};
use super::{EncoderTarget, InputMode, MfDecoder, MfDecoderOptions, MfEncoder, MfEncoderOptions};
use crate::codec::{Backend, BackendCaps, CodecError, EncoderConfig, MF_MIN_DECODE_RESOLUTION};

/// Whether `a` is a real GPU: not a software adapter and not Microsoft's
/// Basic Render Driver (vendor 0x1414, which has no video hardware).
fn has_video_hardware(a: &Adapter) -> bool {
    !a.software && a.vendor_id != 0x1414
}

/// The GPU that decodes: the first real GPU in DXGI order, which puts the
/// adapter of the main display first. `codec_check` found DXVA decoding
/// correct on AMD and NVIDIA GPUs, primary or not.
pub fn decode_adapter() -> Option<Adapter> {
    adapters().ok()?.into_iter().find(has_video_hardware)
}

/// The GPU that encodes, and its first hardware H.264 encoder: the same GPU
/// as [`decode_adapter`], the adapter of the main display. Other GPUs are not
/// tried: `codec_check` found NVIDIA's encoder failing to start
/// (`ActivateObject`, `0x8000FFFF`) on a GTX 1060 that drives no display next
/// to an AMD primary, and a failed open costs about 300 ms.
pub fn encode_transform() -> Option<(Adapter, TransformInfo)> {
    let adapter = decode_adapter()?;
    let list = transforms(TransformKind::Encoder, Scope::Adapter(&adapter)).ok()?;
    let transform = list.into_iter().find(|t| t.hardware)?;
    Some((adapter, transform))
}

/// How long an encode waits for the output of its own frame, as in every
/// `codec_check` run (where each frame came out of its own call).
const ENCODE_OUTPUT_WAIT: Duration = Duration::from_millis(100);

/// The input modes tried, in order: Direct3D textures that this backend
/// fills (every `codec_check` preset case ran this way), then plain system
/// memory if the encoder refuses textures.
const ENCODE_INPUT_MODES: [InputMode; 2] = [InputMode::Texture, InputMode::SystemMemory];

/// The Media Foundation encode backend, when the main GPU has a hardware
/// H.264 encoder. No minimum size: AMD's (RX 9060 XT) and NVIDIA's (GTX 1060,
/// RTX 3060) encoders passed `codec_check` down to 176x144.
pub fn encoder_caps() -> Option<BackendCaps> {
    let (adapter, transform) = encode_transform()?;
    Some(BackendCaps {
        backend: Backend::MediaFoundation,
        encode: true,
        decode: false,
        max_resolution: None,
        min_resolution: None,
        device: Some(format!("{} on {}", transform.name, adapter.name)),
    })
}

/// The hardware encoder of [`encode_transform`]. Errors when there is none or
/// when it will not open, so the caller falls back to openh264.
pub fn open_hardware_encoder(config: &EncoderConfig) -> Result<MfEncoder, CodecError> {
    let (adapter, transform) =
        encode_transform().ok_or(CodecError::Unavailable("a hardware H.264 encoder"))?;
    let target = EncoderTarget::Hardware {
        adapter,
        clsid: transform.clsid,
    };
    let mut last = CodecError::Unavailable("a hardware H.264 encoder");
    for input_mode in ENCODE_INPUT_MODES {
        let options = MfEncoderOptions {
            target: target.clone(),
            input_mode,
            output_wait: ENCODE_OUTPUT_WAIT,
        };
        match MfEncoder::open(config, &options) {
            Ok(e) => return Ok(e),
            Err(e) => {
                tracing::warn!(
                    "{} with {} input did not open: {e}",
                    transform.name,
                    input_mode.name()
                );
                last = e;
            }
        }
    }
    Err(last)
}

/// The Media Foundation decode backend, when this machine has a GPU for it.
pub fn decoder_caps() -> Option<BackendCaps> {
    let adapter = decode_adapter()?;
    Some(BackendCaps {
        backend: Backend::MediaFoundation,
        encode: false,
        decode: true,
        max_resolution: None,
        min_resolution: Some(MF_MIN_DECODE_RESOLUTION),
        device: Some(format!("DXVA on {}", adapter.name)),
    })
}

/// Microsoft's H.264 decoder with DXVA on [`decode_adapter`]. It fails when
/// the decoder refuses the GPU, so the caller falls back to openh264 rather
/// than to Microsoft's software decoder.
pub fn open_dxva_decoder() -> Result<MfDecoder, CodecError> {
    let adapter = decode_adapter().ok_or(CodecError::Unavailable("a GPU for DXVA decoding"))?;
    MfDecoder::open(&MfDecoderOptions {
        adapter: Some(adapter),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{open_decoder, BackendPreference, VideoDecoder};

    #[test]
    fn encoding_only_on_the_main_gpu() {
        if let Some(caps) = encoder_caps() {
            assert!(caps.encode && !caps.decode);
            assert!(caps.min_resolution.is_none());
            let (adapter, transform) = encode_transform().unwrap();
            assert!(has_video_hardware(&adapter), "{}", adapter.label());
            assert_eq!(Some(adapter.luid), decode_adapter().map(|a| a.luid));
            assert!(transform.hardware);
        } else {
            assert!(open_hardware_encoder(&crate::codec::EncoderConfig::new(
                crate::Resolution::new(320, 192),
                crate::scale::VideoProfile::new(
                    crate::scale::Preset::P720,
                    crate::scale::FrameRate::Fps30
                ),
            ))
            .is_err());
        }
    }

    #[test]
    fn decoding_only_and_never_on_the_basic_render_driver() {
        if let Some(caps) = decoder_caps() {
            assert!(caps.decode && !caps.encode);
            assert!(caps.device.is_some_and(|d| d.starts_with("DXVA on ")));
        }
        if let Some(a) = decode_adapter() {
            assert!(has_video_hardware(&a), "{}", a.label());
        }
        // Without a GPU (the CI runner) the decoder is openh264; with one,
        // Media Foundation until the first SPS says otherwise.
        let d = open_decoder(BackendPreference::Auto).unwrap();
        let expected = if decode_adapter().is_some() {
            Backend::MediaFoundation
        } else {
            Backend::Software
        };
        assert_eq!(d.backend(), expected);
    }
}
