//! Which GPU the programs use through Media Foundation.

use super::system::{adapters, Adapter};
use super::{MfDecoder, MfDecoderOptions};
use crate::codec::{Backend, BackendCaps, CodecError, MF_MIN_DECODE_RESOLUTION};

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

/// The Media Foundation decode backend, when this machine has a GPU for it.
/// Encoding is not offered yet.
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
