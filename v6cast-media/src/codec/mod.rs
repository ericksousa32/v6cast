//! H.264 codec abstraction with automatic backend selection.
//!
//! [`open_encoder`] and [`open_decoder`] pick the best available backend for a
//! [`BackendPreference`]: hardware first (VA-API on Linux, when compiled in and
//! when the device reports the needed H.264 profile; on Windows, Media
//! Foundation on the main GPU: its hardware encoder, and Microsoft's decoder
//! with DXVA), then the software backend (openh264). The returned [`FallbackEncoder`] and [`FallbackDecoder`]
//! also switch to software if a hardware backend fails while running.
//!
//! Low-latency settings on every backend: Constrained Baseline or Main, no
//! B-frames, one reference frame, IDR every [`EncoderConfig::keyframe_interval`]
//! (2 s by default) and on demand via [`VideoEncoder::request_keyframe`].
//! The bitstream is Annex B, one access unit per frame.

use std::time::Duration;

use thiserror::Error;

use crate::frame::{FrameError, YuvFrame};
use crate::scale::{FrameRate, Preset, Resolution, VideoProfile};

pub mod h264;
pub mod nv12;
pub mod software;

/// Which implementation runs the codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Backend {
    /// openh264, on the CPU.
    Software,
    /// VA-API (AMD/Intel on Linux).
    Vaapi,
    /// Media Foundation (Windows), hardware or Microsoft's software transforms.
    MediaFoundation,
}

impl std::fmt::Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Backend::Software => "software (openh264)",
            Backend::Vaapi => "VA-API",
            Backend::MediaFoundation => "Media Foundation",
        })
    }
}

/// What the caller wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendPreference {
    /// Hardware when it works, software otherwise.
    #[default]
    Auto,
    SoftwareOnly,
    /// Fail instead of using software.
    HardwareOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CodecError {
    #[error("invalid encoder configuration: {0}")]
    InvalidConfig(&'static str),
    #[error("frame is {got}, the encoder was configured for {expected}")]
    ResolutionMismatch {
        expected: Resolution,
        got: Resolution,
    },
    #[error("no {0} backend is available")]
    Unavailable(&'static str),
    #[error("{backend} backend failed: {message}")]
    Backend { backend: Backend, message: String },
    #[error("bad frame: {0}")]
    Frame(#[from] FrameError),
}

impl CodecError {
    pub(crate) fn backend(backend: Backend, err: impl std::fmt::Display) -> Self {
        CodecError::Backend {
            backend,
            message: err.to_string(),
        }
    }
}

/// H.264 profile. Both have no B-frames, so frames decode in send order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum H264Profile {
    #[default]
    ConstrainedBaseline,
    /// Main without B-frames. Backends that cannot do Main use Constrained Baseline.
    Main,
}

/// Bitrate bounds for a preset, in bits per second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitrateRange {
    pub min_bps: u32,
    pub default_bps: u32,
    pub max_bps: u32,
}

impl BitrateRange {
    pub fn clamp(&self, bps: u32) -> u32 {
        bps.clamp(self.min_bps, self.max_bps)
    }
}

/// Bitrate bounds for screen content at `preset` and `rate`. The adaptive
/// controller (Etapa 3) moves inside this range.
pub fn bitrate_range(preset: Preset, rate: FrameRate) -> BitrateRange {
    const M: u32 = 1_000_000;
    let (min, default, max) = match (preset, rate) {
        (Preset::P720, FrameRate::Fps30) => (1, 3, 5),
        (Preset::P720, FrameRate::Fps60) => (2, 4, 8),
        (Preset::P1080, FrameRate::Fps30) => (2, 5, 10),
        (Preset::P1080, FrameRate::Fps60) => (3, 8, 15),
        (Preset::P1440 | Preset::Native, FrameRate::Fps30) => (4, 10, 18),
        (Preset::P1440 | Preset::Native, FrameRate::Fps60) => (6, 14, 25),
    };
    BitrateRange {
        min_bps: min * M,
        default_bps: default * M,
        max_bps: max * M,
    }
}

/// Encoder settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderConfig {
    /// Encoded size, already scaled and aligned.
    pub resolution: Resolution,
    pub frame_rate: FrameRate,
    pub bitrate_bps: u32,
    pub keyframe_interval: Duration,
    pub profile: H264Profile,
}

impl EncoderConfig {
    /// Settings for `profile` at `resolution`, with the preset's default bitrate.
    pub fn new(resolution: Resolution, profile: VideoProfile) -> Self {
        Self {
            resolution,
            frame_rate: profile.frame_rate,
            bitrate_bps: bitrate_range(profile.preset, profile.frame_rate).default_bps,
            keyframe_interval: Duration::from_secs(2),
            profile: H264Profile::ConstrainedBaseline,
        }
    }

    /// Frames between two periodic IDRs (at least 1).
    pub fn keyframe_interval_frames(&self) -> u32 {
        let frames = self.keyframe_interval.as_millis() * u128::from(self.frame_rate.fps()) / 1000;
        u32::try_from(frames).unwrap_or(u32::MAX).max(1)
    }

    pub fn validate(&self) -> Result<(), CodecError> {
        let r = self.resolution;
        if r.width == 0
            || r.height == 0
            || !r.width.is_multiple_of(2)
            || !r.height.is_multiple_of(2)
        {
            return Err(CodecError::InvalidConfig(
                "resolution must be non-zero and even",
            ));
        }
        if r.width < crate::scale::MIN_ENCODED_SIDE || r.height < crate::scale::MIN_ENCODED_SIDE {
            return Err(CodecError::InvalidConfig(
                "resolution has a side under 16 pixels, the H.264 minimum",
            ));
        }
        if r.width > 4096 || r.height > 4096 {
            return Err(CodecError::InvalidConfig("resolution above 4096 pixels"));
        }
        if self.bitrate_bps == 0 {
            return Err(CodecError::InvalidConfig("bitrate is zero"));
        }
        if self.keyframe_interval.is_zero() {
            return Err(CodecError::InvalidConfig("keyframe interval is zero"));
        }
        Ok(())
    }
}

/// One encoded access unit (Annex B, SPS/PPS in front of every IDR).
#[derive(Clone, PartialEq, Eq)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// Capture timestamp passed to [`VideoEncoder::encode`].
    pub timestamp_us: u64,
}

/// Whether a keyframe request survives an encode: it was made and the encode
/// did not produce an IDR (an error, no output, or a non-IDR frame).
pub(crate) fn keyframe_still_pending(
    requested: bool,
    result: &Result<Option<EncodedFrame>, CodecError>,
) -> bool {
    requested && !matches!(result, Ok(Some(frame)) if frame.keyframe)
}

impl std::fmt::Debug for EncodedFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EncodedFrame")
            .field("len", &self.data.len())
            .field("keyframe", &self.keyframe)
            .field("timestamp_us", &self.timestamp_us)
            .finish()
    }
}

/// Where one encode call spent its time, for a backend that measures it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncodeTiming {
    /// Putting the frame where the encoder reads it: the conversion to the
    /// encoder's format and the upload.
    pub prepare: Duration,
    /// Of `prepare`, the wait to map the upload texture (the GPU still
    /// using it).
    pub map: Duration,
    /// Handing the frame to the encoder and waiting for its output.
    pub encode: Duration,
}

pub trait VideoEncoder: Send {
    fn backend(&self) -> Backend;
    fn config(&self) -> &EncoderConfig;
    /// Encodes one frame. `Ok(None)` when the backend produced no output for it.
    fn encode(
        &mut self,
        frame: &YuvFrame,
        timestamp_us: u64,
    ) -> Result<Option<EncodedFrame>, CodecError>;
    /// The next encoded frame will be an IDR. The request stays pending
    /// through encodes that fail or produce no IDR. VA-API serves a request
    /// that comes right after an IDR one frame later, so that two IDRs are
    /// never adjacent (see `VaapiEncoder::encode`).
    fn request_keyframe(&mut self);
    /// Changes the target bitrate. The next frame may be an IDR.
    fn set_bitrate(&mut self, bps: u32) -> Result<(), CodecError>;
    /// Where the last [`VideoEncoder::encode`] spent its time, when the
    /// backend measures it.
    fn last_timing(&self) -> Option<EncodeTiming> {
        None
    }
}

pub trait VideoDecoder: Send {
    fn backend(&self) -> Backend;
    /// Decodes one access unit. `Ok(None)` when no picture is ready yet
    /// (for example before the first IDR).
    fn decode(&mut self, access_unit: &[u8]) -> Result<Option<YuvFrame>, CodecError>;
}

/// What a backend can do on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendCaps {
    pub backend: Backend,
    pub encode: bool,
    pub decode: bool,
    /// Largest encode size, when the backend reports one.
    pub max_resolution: Option<Resolution>,
    /// Smallest stream size the backend is trusted with, for encode and
    /// decode (see [`VAAPI_MIN_ENCODE_RESOLUTION`]). Smaller streams go to
    /// software.
    pub min_resolution: Option<Resolution>,
    /// What the backend runs on, for people (for example "DXVA on NVIDIA
    /// GeForce RTX 3060"), when there is something to say.
    pub device: Option<String>,
}

/// Smallest stream sent to the VA-API encoder; smaller ones use openh264.
///
/// A 200x100 stream through Mesa's VA-API encoder made the AMD VCN ring page
/// fault and time out (the kernel reset the ring) and Mesa aborted the whole
/// process, which no fallback can catch. 320x192 and 640x368 ran many times on
/// the same GPU (RX 9060 XT) without a kernel event, as did every preset size.
/// The minimum is therefore the smallest size known to work, on both sides,
/// not a measured limit: nobody should search for the real one on a live GPU.
/// The VA-API decoder gets the same minimum: only streams of these sizes are
/// known to be safe on the device.
pub const VAAPI_MIN_ENCODE_RESOLUTION: Resolution = Resolution::new(320, 192);

/// Smallest stream sent to the Media Foundation (DXVA) decoder; smaller ones
/// use openh264. `codec_check` measured DXVA decoding at 720p and 1080p on
/// AMD and NVIDIA GPUs; smaller sizes were not measured, so the VA-API
/// minimum is kept as a guard.
pub const MF_MIN_DECODE_RESOLUTION: Resolution = VAAPI_MIN_ENCODE_RESOLUTION;

impl BackendCaps {
    /// Whether a stream of size `r` (from its SPS) may go to this decoder. The
    /// maximum is not checked here: the decoder reports large sizes itself.
    fn can_decode(&self, r: Resolution) -> bool {
        self.decode
            && self
                .min_resolution
                .is_none_or(|m| r.width >= m.width && r.height >= m.height)
    }

    fn can_encode(&self, r: Resolution) -> bool {
        self.encode
            && self
                .max_resolution
                .is_none_or(|m| r.width <= m.width && r.height <= m.height)
            && self
                .min_resolution
                .is_none_or(|m| r.width >= m.width && r.height >= m.height)
    }
}

/// Backends detected on this machine, hardware first.
pub fn probe() -> Vec<BackendCaps> {
    let mut caps = hardware_caps();
    caps.push(software::caps());
    caps
}

/// Hardware backends compiled into this build and present on this machine.
#[cfg(all(target_os = "linux", feature = "vaapi"))]
fn hardware_caps() -> Vec<BackendCaps> {
    crate::vaapi::probe().into_iter().collect()
}

/// Hardware backends on Windows: Media Foundation, as two entries (the
/// encoder and the decoder say which transform and GPU they use).
#[cfg(windows)]
fn hardware_caps() -> Vec<BackendCaps> {
    crate::mf::encoder_caps()
        .into_iter()
        .chain(crate::mf::decoder_caps())
        .collect()
}

/// Hardware backends compiled into this build: none without the `vaapi` feature.
#[cfg(not(any(all(target_os = "linux", feature = "vaapi"), windows)))]
fn hardware_caps() -> Vec<BackendCaps> {
    Vec::new()
}

fn open_hardware_encoder(
    backend: Backend,
    config: &EncoderConfig,
) -> Result<Box<dyn VideoEncoder>, CodecError> {
    match backend {
        #[cfg(all(target_os = "linux", feature = "vaapi"))]
        Backend::Vaapi => Ok(Box::new(crate::vaapi::VaapiEncoder::new(config)?)),
        #[cfg(windows)]
        Backend::MediaFoundation => Ok(Box::new(crate::mf::open_hardware_encoder(config)?)),
        _ => {
            let _ = config;
            Err(CodecError::Unavailable("hardware encoder"))
        }
    }
}

/// Configurations a hardware encoder refuses by design; `Err` says what.
fn hardware_encoder_accepts(backend: Backend, config: &EncoderConfig) -> Result<(), &'static str> {
    match backend {
        #[cfg(all(target_os = "linux", feature = "vaapi"))]
        Backend::Vaapi => crate::vaapi::encoder_accepts(config),
        _ => {
            let _ = config;
            Ok(())
        }
    }
}

fn open_hardware_decoder(backend: Backend) -> Result<Box<dyn VideoDecoder>, CodecError> {
    match backend {
        #[cfg(all(target_os = "linux", feature = "vaapi"))]
        Backend::Vaapi => Ok(Box::new(crate::vaapi::VaapiDecoder::new()?)),
        #[cfg(windows)]
        Backend::MediaFoundation => Ok(Box::new(crate::mf::open_dxva_decoder()?)),
        _ => Err(CodecError::Unavailable("hardware decoder")),
    }
}

fn software_encoder(config: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, CodecError> {
    Ok(Box::new(software::SoftwareEncoder::new(config)?))
}

fn software_decoder() -> Result<Box<dyn VideoDecoder>, CodecError> {
    Ok(Box::new(software::SoftwareDecoder::new()?))
}

/// Opens an encoder for `config`. See the module docs for the selection order.
pub fn open_encoder(
    config: &EncoderConfig,
    preference: BackendPreference,
) -> Result<FallbackEncoder, CodecError> {
    config.validate()?;
    if preference != BackendPreference::SoftwareOnly {
        for caps in hardware_caps() {
            if !caps.can_encode(config.resolution) {
                continue;
            }
            // A configuration the backend refuses by design (a keyframe
            // interval VA-API cannot use) is an intended fallback, not a fault.
            if let Err(why) = hardware_encoder_accepts(caps.backend, config) {
                tracing::info!("not using the {why}; trying the next backend");
                continue;
            }
            match open_hardware_encoder(caps.backend, config) {
                Ok(enc) => {
                    let allow = preference == BackendPreference::Auto;
                    return Ok(FallbackEncoder::new(enc, allow));
                }
                Err(e) => tracing::warn!("{} encoder unavailable: {e}", caps.backend),
            }
        }
        if preference == BackendPreference::HardwareOnly {
            return Err(CodecError::Unavailable("hardware encoder"));
        }
    }
    Ok(FallbackEncoder::new(software_encoder(config)?, false))
}

/// Opens a decoder. See the module docs for the selection order.
///
/// A hardware decoder is not opened here but at the first SPS, once the
/// stream size is known (see [`FallbackDecoder`]).
pub fn open_decoder(preference: BackendPreference) -> Result<FallbackDecoder, CodecError> {
    if preference != BackendPreference::SoftwareOnly {
        if let Some(caps) = hardware_caps().into_iter().find(|c| c.decode) {
            let backend = caps.backend;
            let hardware = HardwareDecoder {
                caps,
                open: Box::new(move || open_hardware_decoder(backend)),
                required: preference == BackendPreference::HardwareOnly,
            };
            return Ok(FallbackDecoder::sized(hardware));
        }
        if preference == BackendPreference::HardwareOnly {
            return Err(CodecError::Unavailable("hardware decoder"));
        }
    }
    Ok(FallbackDecoder::new(software_decoder()?, false))
}

/// Which decoder a stream gets, from its SPS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecoderChoice {
    Hardware,
    Software,
    /// Hardware only was asked for, and the stream may not go to it.
    Refuse,
}

/// The decoder for a stream of `size` (`None`: its SPS cannot be read). An
/// unknown size counts as too small: the hardware decoder only gets streams
/// known to be at or above its minimum.
fn choose_decoder(caps: &BackendCaps, size: Option<Resolution>, required: bool) -> DecoderChoice {
    match size {
        Some(r) if caps.can_decode(r) => DecoderChoice::Hardware,
        _ if required => DecoderChoice::Refuse,
        _ => DecoderChoice::Software,
    }
}

/// Opens a hardware decoder.
type DecoderOpener = Box<dyn FnMut() -> Result<Box<dyn VideoDecoder>, CodecError> + Send>;

/// A hardware decoder that is opened once a stream fits it.
struct HardwareDecoder {
    caps: BackendCaps,
    open: DecoderOpener,
    /// Hardware only: refuse streams it may not take instead of using software.
    required: bool,
}

/// An encoder that replaces a failing hardware backend with openh264.
///
/// The failing frame is re-encoded by the software encoder, which starts with
/// an IDR, so the stream keeps going. Only one switch happens; software errors
/// are returned as they are.
pub struct FallbackEncoder {
    inner: Box<dyn VideoEncoder>,
    can_fall_back: bool,
    fell_back: bool,
}

impl FallbackEncoder {
    pub fn new(inner: Box<dyn VideoEncoder>, can_fall_back: bool) -> Self {
        Self {
            inner,
            can_fall_back,
            fell_back: false,
        }
    }

    /// True once a hardware failure made the encoder switch to software.
    pub fn fell_back(&self) -> bool {
        self.fell_back
    }
}

impl VideoEncoder for FallbackEncoder {
    fn backend(&self) -> Backend {
        self.inner.backend()
    }

    fn config(&self) -> &EncoderConfig {
        self.inner.config()
    }

    fn encode(
        &mut self,
        frame: &YuvFrame,
        timestamp_us: u64,
    ) -> Result<Option<EncodedFrame>, CodecError> {
        match self.inner.encode(frame, timestamp_us) {
            Err(CodecError::Backend { backend, message })
                if self.can_fall_back && backend != Backend::Software =>
            {
                tracing::warn!("{backend} encoder failed ({message}); switching to software");
                let config = self.inner.config().clone();
                self.inner = software_encoder(&config)?;
                self.can_fall_back = false;
                self.fell_back = true;
                self.inner.encode(frame, timestamp_us)
            }
            other => other,
        }
    }

    fn request_keyframe(&mut self) {
        self.inner.request_keyframe();
    }

    fn set_bitrate(&mut self, bps: u32) -> Result<(), CodecError> {
        self.inner.set_bitrate(bps)
    }

    fn last_timing(&self) -> Option<EncodeTiming> {
        self.inner.last_timing()
    }
}

/// A decoder that picks its backend from the stream and replaces a failing
/// hardware backend with openh264.
///
/// From [`open_decoder`], the backend is chosen at each SPS that changes the
/// stream size: the hardware decoder for streams at or above its minimum size
/// ([`VAAPI_MIN_ENCODE_RESOLUTION`] for VA-API), openh264 below it or when the
/// SPS cannot be read. The hardware decoder is only opened once a stream fits
/// it, so no VA object exists for a small stream. With
/// [`BackendPreference::HardwareOnly`], such a stream is an error instead.
/// Access units before the first SPS give `Ok(None)`: nothing can be decoded
/// without one.
///
/// After a switch caused by a hardware failure, or a switch on an SPS that is
/// not followed by an IDR, pictures resume at the next IDR; the caller should
/// send a keyframe request, which [`FallbackDecoder::take_keyframe_request`]
/// reports.
pub struct FallbackDecoder {
    /// `None` until the first SPS.
    inner: Option<Box<dyn VideoDecoder>>,
    /// `None` for a fixed decoder, software only, or after a hardware failure.
    hardware: Option<HardwareDecoder>,
    /// Stream size of the last SPS, `None` when it could not be read.
    size: Option<Option<Resolution>>,
    can_fall_back: bool,
    fell_back: bool,
    wants_keyframe: bool,
}

impl FallbackDecoder {
    /// Wraps `inner` as it is, whatever the stream size.
    pub fn new(inner: Box<dyn VideoDecoder>, can_fall_back: bool) -> Self {
        Self {
            inner: Some(inner),
            hardware: None,
            size: None,
            can_fall_back,
            fell_back: false,
            wants_keyframe: false,
        }
    }

    /// Chooses between `hardware` and openh264 per stream size.
    fn sized(hardware: HardwareDecoder) -> Self {
        Self {
            inner: None,
            can_fall_back: !hardware.required,
            hardware: Some(hardware),
            size: None,
            fell_back: false,
            wants_keyframe: false,
        }
    }

    /// Picks the decoder for a stream of `size`, the SPS in `access_unit`.
    fn select(&mut self, size: Option<Resolution>, access_unit: &[u8]) -> Result<(), CodecError> {
        if self.size == Some(size) && self.inner.is_some() {
            return Ok(());
        }
        self.size = Some(size);
        let Some(hardware) = self.hardware.as_mut() else {
            if self.inner.is_none() {
                self.inner = Some(software_decoder()?);
            }
            return Ok(());
        };
        let backend = match choose_decoder(&hardware.caps, size, hardware.required) {
            DecoderChoice::Refuse => {
                self.inner = None;
                return Err(CodecError::Unavailable(
                    "hardware decoder for a stream below its minimum size or with an unreadable SPS",
                ));
            }
            DecoderChoice::Hardware => hardware.caps.backend,
            DecoderChoice::Software => Backend::Software,
        };
        if self.inner.as_ref().map(|d| d.backend()) == Some(backend) {
            return Ok(());
        }
        let switching = self.inner.is_some();
        let next = if backend == Backend::Software {
            match size {
                Some(r) => tracing::debug!("{r} stream: software decoder"),
                None => tracing::warn!("unreadable SPS: software decoder"),
            }
            software_decoder()?
        } else {
            match (hardware.open)() {
                Ok(dec) => dec,
                Err(e) if !hardware.required => {
                    tracing::warn!("{backend} decoder unavailable ({e}); using software");
                    self.hardware = None;
                    software_decoder()?
                }
                Err(e) => return Err(e),
            }
        };
        self.inner = Some(next);
        // The new decoder starts at this access unit; without an IDR in it,
        // it has to wait for one.
        if switching && !h264::is_idr(access_unit) {
            self.wants_keyframe = true;
        }
        Ok(())
    }

    pub fn fell_back(&self) -> bool {
        self.fell_back
    }

    /// True once after a switch: the sender should be asked for an IDR.
    pub fn take_keyframe_request(&mut self) -> bool {
        std::mem::take(&mut self.wants_keyframe)
    }
}

impl VideoDecoder for FallbackDecoder {
    /// The backend of the current stream; before the first SPS, the backend
    /// that streams at or above the hardware minimum will get.
    fn backend(&self) -> Backend {
        match (&self.inner, &self.hardware) {
            (Some(inner), _) => inner.backend(),
            (None, Some(hardware)) => hardware.caps.backend,
            (None, None) => Backend::Software,
        }
    }

    fn decode(&mut self, access_unit: &[u8]) -> Result<Option<YuvFrame>, CodecError> {
        // The last SPS of the access unit is the one in force for its slices.
        if let Some(sps) = h264::sps_payloads(access_unit).last() {
            self.select(h264::sps_resolution(sps), access_unit)?;
        }
        let Some(inner) = self.inner.as_mut() else {
            return Ok(None);
        };
        match inner.decode(access_unit) {
            Err(CodecError::Backend { backend, message })
                if self.can_fall_back && backend != Backend::Software =>
            {
                tracing::warn!("{backend} decoder failed ({message}); switching to software");
                let inner = self.inner.insert(software_decoder()?);
                self.hardware = None;
                self.can_fall_back = false;
                self.fell_back = true;
                self.wants_keyframe = true;
                // Works if this access unit is an IDR; otherwise waits for one.
                inner.decode(access_unit).or(Ok(None))
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_keyframe_request_survives_until_an_idr_comes_out() {
        let frame = |keyframe| {
            Ok(Some(EncodedFrame {
                data: vec![0, 0, 0, 1, 0x65],
                keyframe,
                timestamp_us: 0,
            }))
        };
        let failed = Err(CodecError::backend(Backend::Software, "boom"));
        assert!(keyframe_still_pending(true, &failed));
        assert!(keyframe_still_pending(true, &Ok(None)));
        assert!(keyframe_still_pending(true, &frame(false)));
        assert!(!keyframe_still_pending(true, &frame(true)));
        assert!(!keyframe_still_pending(false, &failed));
        assert!(!keyframe_still_pending(false, &Ok(None)));
    }

    use super::*;

    fn config(w: u32, h: u32) -> EncoderConfig {
        EncoderConfig::new(
            Resolution::new(w, h),
            VideoProfile::new(Preset::P1080, FrameRate::Fps60),
        )
    }

    #[test]
    fn bitrate_ranges_grow_with_size_and_rate() {
        let presets = [Preset::P720, Preset::P1080, Preset::P1440];
        for rate in [FrameRate::Fps30, FrameRate::Fps60] {
            let ranges: Vec<_> = presets.iter().map(|p| bitrate_range(*p, rate)).collect();
            for r in &ranges {
                assert!(r.min_bps < r.default_bps && r.default_bps < r.max_bps);
            }
            assert!(ranges
                .windows(2)
                .all(|w| w[0].default_bps < w[1].default_bps));
        }
        for p in presets {
            let (a, b) = (
                bitrate_range(p, FrameRate::Fps30),
                bitrate_range(p, FrameRate::Fps60),
            );
            assert!(a.default_bps < b.default_bps);
        }
        assert_eq!(
            bitrate_range(Preset::Native, FrameRate::Fps60),
            bitrate_range(Preset::P1440, FrameRate::Fps60)
        );
        let r = bitrate_range(Preset::P720, FrameRate::Fps30);
        assert_eq!(r.clamp(0), r.min_bps);
        assert_eq!(r.clamp(u32::MAX), r.max_bps);
    }

    #[test]
    fn keyframe_interval_in_frames() {
        let c = config(1920, 1080);
        assert_eq!(c.keyframe_interval_frames(), 120);
        let c = EncoderConfig {
            keyframe_interval: Duration::from_millis(1),
            frame_rate: FrameRate::Fps30,
            ..c
        };
        assert_eq!(c.keyframe_interval_frames(), 1);
    }

    #[test]
    fn config_validation() {
        assert!(config(1920, 1080).validate().is_ok());
        assert!(config(0, 1080).validate().is_err());
        assert!(config(1921, 1080).validate().is_err());
        assert!(config(8192, 1080).validate().is_err());
        assert!(matches!(
            config(640, 8).validate(),
            Err(CodecError::InvalidConfig(m)) if m.contains("16 pixels")
        ));
        assert!(config(16, 16).validate().is_ok());
        let c = EncoderConfig {
            bitrate_bps: 0,
            ..config(64, 64)
        };
        assert!(c.validate().is_err());
    }

    /// A "hardware" encoder that fails after `ok_frames` frames.
    struct FlakyEncoder {
        config: EncoderConfig,
        ok_frames: u32,
    }

    impl VideoEncoder for FlakyEncoder {
        fn backend(&self) -> Backend {
            Backend::Vaapi
        }
        fn config(&self) -> &EncoderConfig {
            &self.config
        }
        fn encode(
            &mut self,
            _frame: &YuvFrame,
            timestamp_us: u64,
        ) -> Result<Option<EncodedFrame>, CodecError> {
            if self.ok_frames == 0 {
                return Err(CodecError::backend(Backend::Vaapi, "GPU hang"));
            }
            self.ok_frames -= 1;
            Ok(Some(EncodedFrame {
                data: vec![0, 0, 0, 1, 0x65],
                keyframe: true,
                timestamp_us,
            }))
        }
        fn request_keyframe(&mut self) {}
        fn set_bitrate(&mut self, _bps: u32) -> Result<(), CodecError> {
            Ok(())
        }
    }

    #[test]
    fn failing_hardware_encoder_falls_back_to_software() {
        let cfg = config(64, 64);
        let flaky = FlakyEncoder {
            config: cfg.clone(),
            ok_frames: 1,
        };
        let mut enc = FallbackEncoder::new(Box::new(flaky), true);
        let frame = YuvFrame::black(cfg.resolution).unwrap();
        assert_eq!(enc.backend(), Backend::Vaapi);
        enc.encode(&frame, 0).unwrap().unwrap();
        // The second frame fails on "hardware" and is re-encoded in software.
        let out = enc.encode(&frame, 1).unwrap().unwrap();
        assert!(enc.fell_back());
        assert_eq!(enc.backend(), Backend::Software);
        assert!(out.keyframe, "software restarts with an IDR");
        assert_eq!(out.timestamp_us, 1);
        let mut dec = open_decoder(BackendPreference::SoftwareOnly).unwrap();
        assert!(dec.decode(&out.data).unwrap().is_some());
    }

    #[test]
    fn hardware_errors_surface_when_fallback_is_off() {
        let cfg = config(64, 64);
        let flaky = FlakyEncoder {
            config: cfg.clone(),
            ok_frames: 0,
        };
        let mut enc = FallbackEncoder::new(Box::new(flaky), false);
        let frame = YuvFrame::black(cfg.resolution).unwrap();
        assert!(matches!(
            enc.encode(&frame, 0),
            Err(CodecError::Backend {
                backend: Backend::Vaapi,
                ..
            })
        ));
    }

    struct BrokenDecoder;

    impl VideoDecoder for BrokenDecoder {
        fn backend(&self) -> Backend {
            Backend::Vaapi
        }
        fn decode(&mut self, _au: &[u8]) -> Result<Option<YuvFrame>, CodecError> {
            Err(CodecError::backend(Backend::Vaapi, "context lost"))
        }
    }

    #[test]
    fn failing_hardware_decoder_falls_back_and_asks_for_a_keyframe() {
        let cfg = config(64, 64);
        let mut enc = open_encoder(&cfg, BackendPreference::SoftwareOnly).unwrap();
        let idr = enc
            .encode(&YuvFrame::black(cfg.resolution).unwrap(), 0)
            .unwrap()
            .unwrap();
        let mut dec = FallbackDecoder::new(Box::new(BrokenDecoder), true);
        let picture = dec.decode(&idr.data).unwrap();
        assert!(picture.is_some());
        assert_eq!(dec.backend(), Backend::Software);
        assert!(dec.take_keyframe_request());
        assert!(!dec.take_keyframe_request());
    }

    /// Stand-in for a hardware decoder: records the SPS sizes it is given
    /// and never touches a device.
    struct FakeHardwareDecoder {
        seen: std::sync::Arc<std::sync::Mutex<Vec<Option<Resolution>>>>,
    }

    impl VideoDecoder for FakeHardwareDecoder {
        fn backend(&self) -> Backend {
            Backend::Vaapi
        }
        fn decode(&mut self, au: &[u8]) -> Result<Option<YuvFrame>, CodecError> {
            let mut seen = self.seen.lock().unwrap();
            seen.extend(
                h264::sps_payloads(au)
                    .iter()
                    .map(|s| h264::sps_resolution(s)),
            );
            Ok(None)
        }
    }

    struct FakeHardware {
        opened: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        seen: std::sync::Arc<std::sync::Mutex<Vec<Option<Resolution>>>>,
    }

    impl FakeHardware {
        fn opened(&self) -> usize {
            self.opened.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn seen(&self) -> Vec<Option<Resolution>> {
            self.seen.lock().unwrap().clone()
        }
    }

    /// A size-choosing decoder whose hardware side is a fake with the VA-API
    /// minimum; `works: false` makes opening it fail.
    fn sized_decoder(required: bool, works: bool) -> (FallbackDecoder, FakeHardware) {
        let fake = FakeHardware {
            opened: Default::default(),
            seen: Default::default(),
        };
        let (opened, seen) = (fake.opened.clone(), fake.seen.clone());
        let hardware = HardwareDecoder {
            caps: BackendCaps {
                backend: Backend::Vaapi,
                encode: true,
                decode: true,
                max_resolution: None,
                min_resolution: Some(VAAPI_MIN_ENCODE_RESOLUTION),
                device: None,
            },
            open: Box::new(move || {
                opened.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if !works {
                    return Err(CodecError::Unavailable("fake device"));
                }
                Ok(Box::new(FakeHardwareDecoder { seen: seen.clone() }))
            }),
            required,
        };
        (FallbackDecoder::sized(hardware), fake)
    }

    /// Three access units of an openh264 stream: IDR (with SPS), P, P.
    fn stream(w: u32, h: u32) -> Vec<Vec<u8>> {
        let cfg = config(w, h);
        let mut enc = open_encoder(&cfg, BackendPreference::SoftwareOnly).unwrap();
        (0..3)
            .map(|t| {
                enc.encode(&YuvFrame::black(cfg.resolution).unwrap(), t)
                    .unwrap()
                    .unwrap()
                    .data
            })
            .collect()
    }

    #[test]
    fn decoder_choice_follows_the_sps_size() {
        let caps = BackendCaps {
            backend: Backend::Vaapi,
            encode: true,
            decode: true,
            max_resolution: None,
            min_resolution: Some(VAAPI_MIN_ENCODE_RESOLUTION),
            device: None,
        };
        let size = |w, h| Some(Resolution::new(w, h));
        for required in [false, true] {
            assert_eq!(
                choose_decoder(&caps, size(320, 192), required),
                DecoderChoice::Hardware
            );
            assert_eq!(
                choose_decoder(&caps, size(2560, 1440), required),
                DecoderChoice::Hardware
            );
        }
        for small in [size(200, 100), size(318, 1080), size(1920, 190), None] {
            assert_eq!(
                choose_decoder(&caps, small, false),
                DecoderChoice::Software,
                "{small:?}"
            );
            assert_eq!(
                choose_decoder(&caps, small, true),
                DecoderChoice::Refuse,
                "{small:?}"
            );
        }
        let no_decode = BackendCaps {
            decode: false,
            ..caps
        };
        assert_eq!(
            choose_decoder(&no_decode, size(1920, 1080), false),
            DecoderChoice::Software
        );
    }

    #[test]
    fn small_streams_never_open_the_hardware_decoder() {
        let (mut dec, fake) = sized_decoder(false, true);
        assert_eq!(dec.backend(), Backend::Vaapi, "the backend big streams get");
        for au in stream(200, 100) {
            assert!(dec.decode(&au).unwrap().is_some(), "decoded in software");
        }
        assert_eq!(dec.backend(), Backend::Software);
        assert_eq!(fake.opened(), 0);
        assert!(!dec.fell_back() && !dec.take_keyframe_request());
    }

    #[test]
    fn the_decoder_follows_size_changes_between_sequences() {
        let (mut dec, fake) = sized_decoder(false, true);
        let big = Some(Resolution::new(640, 368));
        let edge = Some(Resolution::new(320, 192));
        for au in stream(640, 368) {
            assert!(
                dec.decode(&au).unwrap().is_none(),
                "the fake outputs nothing"
            );
        }
        assert_eq!((dec.backend(), fake.opened()), (Backend::Vaapi, 1));
        // The window shrinks: a new sequence below the minimum goes to software,
        // and the hardware decoder never sees its SPS.
        for au in stream(318, 192) {
            assert!(dec.decode(&au).unwrap().is_some());
        }
        assert_eq!(dec.backend(), Backend::Software);
        // Back to a size the hardware takes: opened again, at the boundary too.
        for au in stream(320, 192) {
            dec.decode(&au).unwrap();
        }
        assert_eq!((dec.backend(), fake.opened()), (Backend::Vaapi, 2));
        assert_eq!(fake.seen(), vec![big, edge]);
        // Each switch came with an IDR, so no keyframe request is needed.
        assert!(!dec.take_keyframe_request());
    }

    /// The SPS and PPS of an access unit, with its IDR slice cut off.
    fn parameter_sets_only(au: &[u8]) -> Vec<u8> {
        let idr = (0..au.len().saturating_sub(3))
            .find(|&i| au[i..i + 3] == [0, 0, 1] && au[i + 3] & 0x1f == h264::NAL_IDR)
            .expect("an IDR slice");
        // Drop the leading zero of a 4-byte start code too.
        let end = if idr > 0 && au[idr - 1] == 0 {
            idr - 1
        } else {
            idr
        };
        au[..end].to_vec()
    }

    #[test]
    fn a_switch_on_an_sps_without_idr_asks_for_a_keyframe() {
        let (mut dec, fake) = sized_decoder(false, true);
        for au in stream(640, 368) {
            dec.decode(&au).unwrap();
        }
        assert_eq!(dec.backend(), Backend::Vaapi);
        assert!(!dec.take_keyframe_request());
        // Hardware -> software on an SPS that no IDR follows: the new decoder
        // cannot start until one comes, so the sender has to be asked.
        let small = parameter_sets_only(&stream(200, 100)[0]);
        assert!(!h264::is_idr(&small) && !h264::sps_payloads(&small).is_empty());
        let _ = dec.decode(&small);
        assert_eq!(dec.backend(), Backend::Software);
        assert!(dec.take_keyframe_request(), "hardware -> software");
        assert!(!dec.take_keyframe_request(), "reported once");
        // Software -> hardware, the same.
        let big = parameter_sets_only(&stream(1280, 720)[0]);
        let _ = dec.decode(&big);
        assert_eq!((dec.backend(), fake.opened()), (Backend::Vaapi, 2));
        assert!(dec.take_keyframe_request(), "software -> hardware");
        assert!(!dec.fell_back(), "a size switch is not a failure");
    }

    #[test]
    fn unreadable_or_missing_sps_never_reaches_the_hardware_decoder() {
        // Before any SPS: nothing opened, nothing decoded.
        let (mut dec, fake) = sized_decoder(false, true);
        let p_frame = stream(640, 368).remove(1);
        assert!(dec.decode(&p_frame).unwrap().is_none());
        assert_eq!(fake.opened(), 0);
        // A truncated SPS: software, and the hardware is not opened.
        let broken = [0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1e, 0, 0, 0, 1, 0x65, 0x88];
        let _ = dec.decode(&broken);
        assert_eq!((dec.backend(), fake.opened()), (Backend::Software, 0));
        // Hardware only: an error instead, for small and unreadable streams.
        let (mut dec, fake) = sized_decoder(true, true);
        assert!(matches!(
            dec.decode(&broken),
            Err(CodecError::Unavailable(_))
        ));
        let small = stream(200, 100);
        assert!(matches!(
            dec.decode(&small[0]),
            Err(CodecError::Unavailable(_))
        ));
        assert!(
            dec.decode(&small[1]).unwrap().is_none(),
            "no decoder after a refusal"
        );
        assert_eq!(fake.opened(), 0);
        assert!(fake.seen().is_empty());
    }

    #[test]
    fn a_hardware_decoder_that_cannot_open_leaves_software() {
        let (mut dec, fake) = sized_decoder(false, false);
        for au in stream(640, 368) {
            assert!(dec.decode(&au).unwrap().is_some());
        }
        assert_eq!((dec.backend(), fake.opened()), (Backend::Software, 1));
        // It is not retried for the next sequence.
        dec.decode(&stream(1280, 720)[0]).unwrap();
        assert_eq!(fake.opened(), 1);
        // Hardware only: the open error is returned.
        let (mut dec, _fake) = sized_decoder(true, false);
        assert!(dec.decode(&stream(640, 368)[0]).is_err());
    }

    #[test]
    fn hardware_size_limits_route_small_streams_to_software() {
        let caps = BackendCaps {
            backend: Backend::Vaapi,
            encode: true,
            decode: true,
            max_resolution: Some(Resolution::new(4096, 4096)),
            min_resolution: Some(VAAPI_MIN_ENCODE_RESOLUTION),
            device: None,
        };
        assert!(caps.can_encode(Resolution::new(320, 192)));
        assert!(caps.can_encode(Resolution::new(2560, 1440)));
        for r in [(200, 100), (318, 1080), (1920, 190), (4098, 1080)] {
            assert!(!caps.can_encode(Resolution::new(r.0, r.1)), "{r:?}");
        }
        assert!(software::caps().can_encode(Resolution::new(16, 16)));
    }

    #[test]
    fn probe_always_lists_software_last() {
        let caps = probe();
        let last = caps.last().unwrap();
        assert_eq!(last.backend, Backend::Software);
        assert!(last.encode && last.decode);
    }

    #[test]
    fn auto_selection_always_returns_a_working_encoder() {
        let cfg = config(320, 180);
        let mut enc = open_encoder(&cfg, BackendPreference::Auto).unwrap();
        let out = enc
            .encode(&YuvFrame::black(cfg.resolution).unwrap(), 7)
            .unwrap()
            .unwrap();
        assert!(out.keyframe);
        assert!(open_encoder(&config(0, 0), BackendPreference::Auto).is_err());
    }
}
