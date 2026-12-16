//! H.264 encoding through a Media Foundation encoder transform.
//!
//! Hardware encoder MFTs are asynchronous: they ask for input with
//! `METransformNeedInput` and announce output with `METransformHaveOutput`.
//! Each [`MfEncoder::encode`] call waits for one input request, submits the
//! frame and then waits (up to [`MfEncoderOptions::output_wait`]) for its
//! output, so a low-latency encoder returns each frame from the call that
//! submitted it. Microsoft's software encoder is synchronous and is driven
//! with plain `ProcessInput`/`ProcessOutput`.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_WRITE,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_Base, eAVEncH264VProfile_Main,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer,
    IMFActivate, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform, MEError,
    METransformDrainComplete, METransformHaveOutput, METransformNeedInput, MFCreate2DMediaBuffer,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFSampleExtension_CleanPoint, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MF_EVENT_FLAG_NO_WAIT, MF_E_NOTACCEPTING, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows::Win32::System::Variant::VARIANT;

use super::d3d::D3d;
use super::inventory::{self, Scope, TransformInfo, TransformKind};
use super::system::Adapter;
use super::{backend_error, describe, describe_code, win_error, MfThread, Worker};
use crate::codec::{
    h264, keyframe_still_pending, nv12, CodecError, EncodeTiming, EncodedFrame, EncoderConfig,
    H264Profile, VideoEncoder,
};
use crate::frame::YuvFrame;
use crate::scale::Resolution;
use crate::Backend;

/// How frames reach the encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputMode {
    /// NV12 in system memory, no Direct3D device given to the MFT.
    SystemMemory,
    /// NV12 in system memory, with a Direct3D 11 device manager set on the
    /// MFT (it uploads the frames itself).
    DeviceManager,
    /// NV12 Direct3D 11 textures that this backend uploads, with the device
    /// manager set on the MFT.
    Texture,
}

impl InputMode {
    pub const ALL: [InputMode; 3] = [
        InputMode::Texture,
        InputMode::DeviceManager,
        InputMode::SystemMemory,
    ];

    pub fn name(self) -> &'static str {
        match self {
            InputMode::SystemMemory => "system-memory",
            InputMode::DeviceManager => "device-manager",
            InputMode::Texture => "texture",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.name() == s)
    }
}

/// Which encoder transform to open.
#[derive(Debug, Clone)]
pub enum EncoderTarget {
    /// A hardware MFT of `adapter`, by CLSID.
    Hardware { adapter: Adapter, clsid: GUID },
    /// A synchronous software MFT, by CLSID.
    Software { clsid: GUID },
}

#[derive(Debug, Clone)]
pub struct MfEncoderOptions {
    pub target: EncoderTarget,
    pub input_mode: InputMode,
    /// How long an encode waits for the output of the frame it submitted
    /// once the encoder has produced its first output. A frame not out by
    /// then comes out of a later call.
    pub output_wait: Duration,
}

/// One encoder property set at open, and what the encoder said.
#[derive(Debug, Clone)]
pub struct Setting {
    pub name: &'static str,
    pub value: String,
    /// `Err` holds the HRESULT text.
    pub result: Result<(), String>,
    /// The value read back after the media types were set, when readable.
    pub read_back: Option<String>,
}

/// What opening the encoder found and did.
#[derive(Debug, Clone)]
pub struct EncoderSetup {
    pub transform: TransformInfo,
    pub asynchronous: bool,
    pub d3d11_aware: bool,
    pub input_mode: InputMode,
    pub d3d_feature_level: Option<String>,
    /// Texture bind flags used, in texture mode.
    pub texture_bind_flags: Option<u32>,
    pub settings: Vec<Setting>,
    /// Whether the encoder took the output type with the requested profile.
    pub output_type: Result<(), String>,
    pub input_type_from_encoder: bool,
    pub provides_samples: bool,
    pub open_time: Duration,
}

/// Running counts of things worth logging.
#[derive(Debug, Clone, Copy, Default)]
pub struct EncoderCounters {
    /// IDR access units that came without an SPS and got the stored
    /// sequence header put in front.
    pub sps_prepended: u32,
    /// IDRs without an SPS and no sequence header to add.
    pub idr_without_sps: u32,
    /// Outputs whose clean-point flag disagreed with the bitstream.
    pub cleanpoint_mismatch: u32,
    /// Outputs that did not start with an Annex B start code.
    pub not_annex_b: u32,
    pub stream_changes: u32,
    pub force_keyframe_errors: u32,
    pub other_events: u32,
    /// Most outputs waiting at once (more than one means the encoder ran
    /// ahead of the calls).
    pub max_queued: usize,
    /// Encodes that returned no frame.
    pub empty_returns: u32,
    /// Where the last encode spent its time.
    pub last_timing: EncodeTiming,
}

enum Job {
    Encode {
        frame: YuvFrame,
        timestamp_us: u64,
        force_keyframe: bool,
    },
    SetBitrate(u32),
}

enum Reply {
    Encoded(Result<Option<EncodedFrame>, CodecError>, EncoderCounters),
    Bitrate(Result<(), CodecError>),
}

/// A Media Foundation H.264 encoder on its own thread.
pub struct MfEncoder {
    worker: Worker<Job, Reply>,
    config: EncoderConfig,
    setup: EncoderSetup,
    keyframe_requested: bool,
    last_was_idr: bool,
    counters: EncoderCounters,
}

impl MfEncoder {
    pub fn open(config: &EncoderConfig, options: &MfEncoderOptions) -> Result<Self, CodecError> {
        config.validate()?;
        let (cfg, opts) = (config.clone(), options.clone());
        let (worker, setup) = Worker::spawn("v6cast-mf-encoder", move |ready, jobs, replies| {
            // Hardware encoders wait on Windows' timer inside their drivers.
            let _timer = matches!(opts.target, EncoderTarget::Hardware { .. })
                .then(super::timer::FineTimer::new);
            let _mf = match MfThread::start() {
                Ok(m) => m,
                Err(e) => {
                    let _ = ready.send(Err(e));
                    return;
                }
            };
            let mut core = match Core::open(&cfg, &opts) {
                Ok((core, setup)) => {
                    let _ = ready.send(Ok(setup));
                    core
                }
                Err(e) => {
                    let _ = ready.send(Err(e));
                    return;
                }
            };
            for job in jobs {
                let reply = match job {
                    Job::Encode {
                        frame,
                        timestamp_us,
                        force_keyframe,
                    } => {
                        let r = core.encode(&frame, timestamp_us, force_keyframe);
                        Reply::Encoded(r, core.counters)
                    }
                    Job::SetBitrate(bps) => Reply::Bitrate(core.set_bitrate(bps)),
                };
                if replies.send(reply).is_err() {
                    break;
                }
            }
        })?;
        Ok(Self {
            worker,
            config: config.clone(),
            setup,
            keyframe_requested: false,
            last_was_idr: false,
            counters: EncoderCounters::default(),
        })
    }

    pub fn setup(&self) -> &EncoderSetup {
        &self.setup
    }

    pub fn counters(&self) -> EncoderCounters {
        self.counters
    }
}

impl VideoEncoder for MfEncoder {
    fn backend(&self) -> Backend {
        Backend::MediaFoundation
    }

    fn config(&self) -> &EncoderConfig {
        &self.config
    }

    fn encode(
        &mut self,
        frame: &YuvFrame,
        timestamp_us: u64,
    ) -> Result<Option<EncodedFrame>, CodecError> {
        if frame.resolution() != self.config.resolution {
            return Err(CodecError::ResolutionMismatch {
                expected: self.config.resolution,
                got: frame.resolution(),
            });
        }
        // Two IDRs in a row waste bits for nothing: a request right after
        // an IDR is served by the next frame (as on VA-API).
        let force_keyframe = self.keyframe_requested && !self.last_was_idr;
        let reply = self.worker.call(Job::Encode {
            frame: frame.clone(),
            timestamp_us,
            force_keyframe,
        })?;
        let Reply::Encoded(result, counters) = reply else {
            return Err(backend_error("worker answered the wrong job"));
        };
        self.counters = counters;
        if let Ok(Some(out)) = &result {
            self.last_was_idr = out.keyframe;
        }
        self.keyframe_requested = keyframe_still_pending(self.keyframe_requested, &result);
        result
    }

    fn request_keyframe(&mut self) {
        self.keyframe_requested = true;
    }

    fn set_bitrate(&mut self, bps: u32) -> Result<(), CodecError> {
        if bps == 0 {
            return Err(CodecError::InvalidConfig("bitrate is zero"));
        }
        match self.worker.call(Job::SetBitrate(bps))? {
            Reply::Bitrate(r) => {
                r?;
                self.config.bitrate_bps = bps;
                Ok(())
            }
            Reply::Encoded(..) => Err(backend_error("worker answered the wrong job")),
        }
    }

    fn last_timing(&self) -> Option<EncodeTiming> {
        Some(self.counters.last_timing)
    }
}

const TEXTURE_RING: usize = 8;

fn pack(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

fn variant_text(v: &VARIANT) -> String {
    if let Ok(b) = bool::try_from(v) {
        if v.vt() == windows::Win32::System::Variant::VT_BOOL {
            return b.to_string();
        }
    }
    if let Ok(n) = u64::try_from(v) {
        return n.to_string();
    }
    if let Ok(n) = u32::try_from(v) {
        return n.to_string();
    }
    format!("{v:?}")
}

/// Everything that lives on the worker thread.
struct Core {
    activate: IMFActivate,
    transform: IMFTransform,
    events: Option<IMFMediaEventGenerator>,
    codec: Option<ICodecAPI>,
    d3d: Option<D3d>,
    textures: Vec<ID3D11Texture2D>,
    staging: Option<ID3D11Texture2D>,
    next_texture: usize,
    mode: InputMode,
    resolution: Resolution,
    frame_duration: i64,
    need_input: u32,
    pending: VecDeque<EncodedFrame>,
    sequence_header: Option<Vec<u8>>,
    got_output: bool,
    output_wait: Duration,
    last_timestamp_us: u64,
    counters: EncoderCounters,
    /// Wait to map the staging texture in the last encode.
    last_map: Duration,
}

impl Core {
    fn open(
        config: &EncoderConfig,
        options: &MfEncoderOptions,
    ) -> Result<(Core, EncoderSetup), CodecError> {
        let started = Instant::now();
        let (activate, info, adapter) = match &options.target {
            EncoderTarget::Hardware { adapter, clsid } => {
                let (a, i) =
                    inventory::find(TransformKind::Encoder, Scope::Adapter(adapter), clsid)?;
                (a, i, Some(adapter))
            }
            EncoderTarget::Software { clsid } => {
                let (a, i) = inventory::find(TransformKind::Encoder, Scope::Software, clsid)?;
                (a, i, None)
            }
        };
        // SAFETY: COM calls on live objects from this thread.
        let transform: IMFTransform = unsafe { activate.ActivateObject() }
            .map_err(|e| win_error("IMFActivate::ActivateObject", &e))?;
        let attrs = unsafe { transform.GetAttributes() }.ok();
        let get = |key: &GUID| {
            attrs
                .as_ref()
                .and_then(|a| unsafe { a.GetUINT32(key) }.ok())
        };
        let asynchronous = get(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
        let d3d11_aware = get(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0;
        let mut settings = Vec::new();
        if asynchronous {
            let a = attrs
                .as_ref()
                .ok_or_else(|| backend_error("async MFT without attributes"))?;
            unsafe { a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }
                .map_err(|e| win_error("MF_TRANSFORM_ASYNC_UNLOCK", &e))?;
        }
        if let Some(a) = &attrs {
            settings.push(Setting {
                name: "MF_LOW_LATENCY attribute",
                value: "1".into(),
                result: unsafe { a.SetUINT32(&MF_LOW_LATENCY, 1) }.map_err(|e| describe(&e)),
                read_back: None,
            });
        }

        let mut d3d = None;
        if options.input_mode != InputMode::SystemMemory {
            let adapter = adapter
                .ok_or_else(|| backend_error("a Direct3D input mode needs a hardware target"))?;
            let device = D3d::new(adapter)?;
            unsafe {
                transform.ProcessMessage(
                    MFT_MESSAGE_SET_D3D_MANAGER,
                    device.manager.as_raw() as usize,
                )
            }
            .map_err(|e| win_error("MFT_MESSAGE_SET_D3D_MANAGER", &e))?;
            d3d = Some(device);
        }
        let d3d_feature_level = d3d.as_ref().map(D3d::feature_level_name);

        let codec = transform.cast::<ICodecAPI>().ok();
        let r = config.resolution;
        let fps = u32::from(config.frame_rate.fps());
        let gop = config.keyframe_interval_frames();
        let main = config.profile == H264Profile::Main;
        // `alt`: a second VARIANT type to try for flags, which transforms
        // disagree on (Microsoft's encoder takes VT_BOOL, its decoder VT_UI4).
        let mut set = |name: &'static str,
                       key: GUID,
                       value: VARIANT,
                       alt: Option<VARIANT>,
                       mut shown: String| {
            let result = match &codec {
                Some(c) => match unsafe { c.SetValue(&key, &value) } {
                    Ok(()) => Ok(()),
                    Err(first) => match &alt {
                        None => Err(describe(&first)),
                        Some(alt) => match unsafe { c.SetValue(&key, alt) } {
                            Ok(()) => {
                                shown.push_str(" (taken as VT_UI4, VT_BOOL refused)");
                                Ok(())
                            }
                            Err(second) => Err(format!(
                                "VT_BOOL: {}; VT_UI4: {}",
                                describe(&first),
                                describe(&second)
                            )),
                        },
                    },
                },
                None => Err("no ICodecAPI".into()),
            };
            settings.push(Setting {
                name,
                value: shown,
                result,
                read_back: None,
            });
            key
        };
        // Rate control first: some encoders only take it before the types.
        let keys = [
            set(
                "rate control",
                CODECAPI_AVEncCommonRateControlMode,
                VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
                None,
                "CBR".into(),
            ),
            set(
                "mean bitrate",
                CODECAPI_AVEncCommonMeanBitRate,
                VARIANT::from(config.bitrate_bps),
                None,
                config.bitrate_bps.to_string(),
            ),
            set(
                "low latency",
                CODECAPI_AVLowLatencyMode,
                VARIANT::from(true),
                Some(VARIANT::from(1u32)),
                "true".into(),
            ),
            set(
                "GOP size",
                CODECAPI_AVEncMPVGOPSize,
                VARIANT::from(gop),
                None,
                gop.to_string(),
            ),
            set(
                "B-frames",
                CODECAPI_AVEncMPVDefaultBPictureCount,
                VARIANT::from(0u32),
                None,
                "0".into(),
            ),
        ];
        let cabac_key = main.then(|| {
            set(
                "CABAC",
                CODECAPI_AVEncH264CABACEnable,
                VARIANT::from(true),
                Some(VARIANT::from(1u32)),
                "true".into(),
            )
        });

        // Output type first, then input, as Media Foundation encoders want.
        let profile = if main {
            eAVEncH264VProfile_Main.0 as u32
        } else {
            eAVEncH264VProfile_Base.0 as u32
        };
        let output_type = (|| -> windows::core::Result<()> {
            let t: IMFMediaType = unsafe { MFCreateMediaType() }?;
            unsafe {
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                t.SetUINT32(&MF_MT_AVG_BITRATE, config.bitrate_bps)?;
                t.SetUINT64(&MF_MT_FRAME_SIZE, pack(r.width, r.height))?;
                t.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
                t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
                t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                t.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)?;
                transform.SetOutputType(0, &t, 0)
            }
        })();
        if let Err(e) = &output_type {
            return Err(win_error("SetOutputType (H.264)", e));
        }

        let mut input_type_from_encoder = false;
        let input = (|| -> windows::core::Result<IMFMediaType> {
            let t: IMFMediaType = unsafe { MFCreateMediaType() }?;
            let mut i = 0;
            while let Ok(avail) = unsafe { transform.GetInputAvailableType(0, i) } {
                i += 1;
                if unsafe { avail.GetGUID(&MF_MT_SUBTYPE) }.ok() == Some(MFVideoFormat_NV12) {
                    unsafe { avail.CopyAllItems(&t) }?;
                    input_type_from_encoder = true;
                    break;
                }
                if i > 64 {
                    break;
                }
            }
            unsafe {
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
                t.SetUINT64(&MF_MT_FRAME_SIZE, pack(r.width, r.height))?;
                t.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
                t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
                t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                if options.input_mode != InputMode::Texture {
                    t.SetUINT32(&MF_MT_DEFAULT_STRIDE, r.width)?;
                }
            }
            Ok(t)
        })()
        .map_err(|e| win_error("NV12 input type", &e))?;
        unsafe { transform.SetInputType(0, &input, 0) }
            .map_err(|e| win_error("SetInputType (NV12)", &e))?;

        // Again after the types: some encoders reset it there.
        if let Some(c) = &codec {
            let _ = unsafe {
                c.SetValue(
                    &CODECAPI_AVEncCommonMeanBitRate,
                    &VARIANT::from(config.bitrate_bps),
                )
            };
        }
        if let Some(c) = &codec {
            let read: Vec<(GUID, String)> = keys
                .iter()
                .chain(cabac_key.iter())
                .filter_map(|k| {
                    unsafe { c.GetValue(k) }
                        .ok()
                        .map(|v| (*k, variant_text(&v)))
                })
                .collect();
            let all_keys: Vec<GUID> = keys.iter().chain(cabac_key.iter()).copied().collect();
            for (setting, key) in settings
                .iter_mut()
                .filter(|s| s.name != "MF_LOW_LATENCY attribute")
                .zip(all_keys)
            {
                setting.read_back = read.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone());
            }
        }

        let info_out = unsafe { transform.GetOutputStreamInfo(0) }
            .map_err(|e| win_error("GetOutputStreamInfo", &e))?;
        let provides_samples = info_out.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                as u32
            != 0;

        let events = if asynchronous {
            Some(
                transform
                    .cast::<IMFMediaEventGenerator>()
                    .map_err(|e| win_error("IMFMediaEventGenerator", &e))?,
            )
        } else {
            None
        };
        unsafe {
            // No MFT_MESSAGE_COMMAND_FLUSH here: Microsoft's software encoder
            // refuses it before streaming starts (0x80004005).
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| win_error("MFT_MESSAGE_NOTIFY_BEGIN_STREAMING", &e))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| win_error("MFT_MESSAGE_NOTIFY_START_OF_STREAM", &e))?;
        }

        let mut core = Core {
            activate,
            transform,
            events,
            codec,
            d3d,
            textures: Vec::new(),
            staging: None,
            next_texture: 0,
            mode: options.input_mode,
            resolution: r,
            frame_duration: 10_000_000 / i64::from(fps),
            need_input: 0,
            pending: VecDeque::new(),
            sequence_header: None,
            got_output: false,
            output_wait: options.output_wait,
            last_timestamp_us: 0,
            counters: EncoderCounters::default(),
            last_map: Duration::ZERO,
        };
        let texture_bind_flags = if core.mode == InputMode::Texture {
            Some(core.create_textures()?)
        } else {
            None
        };
        let setup = EncoderSetup {
            transform: info,
            asynchronous,
            d3d11_aware,
            input_mode: options.input_mode,
            d3d_feature_level,
            texture_bind_flags,
            settings,
            output_type: Ok(()),
            input_type_from_encoder,
            provides_samples,
            open_time: started.elapsed(),
        };
        Ok((core, setup))
    }

    /// The texture ring and the staging texture; returns the bind flags used.
    fn create_textures(&mut self) -> Result<u32, CodecError> {
        let d3d = self
            .d3d
            .as_ref()
            .ok_or_else(|| backend_error("no Direct3D device"))?;
        let r = self.resolution;
        let mut desc = D3D11_TEXTURE2D_DESC {
            Width: r.width,
            Height: r.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut used = desc.BindFlags;
        for attempt in 0..2 {
            if attempt == 1 {
                desc.BindFlags = 0;
                used = 0;
                self.textures.clear();
            }
            let mut ok = true;
            for _ in 0..TEXTURE_RING {
                let mut t = None;
                // SAFETY: valid descriptor and out-pointer.
                if unsafe { d3d.device.CreateTexture2D(&desc, None, Some(&mut t)) }.is_err() {
                    ok = false;
                    break;
                }
                if let Some(t) = t {
                    self.textures.push(t);
                }
            }
            if ok {
                break;
            }
            if attempt == 1 {
                return Err(backend_error("CreateTexture2D (NV12) failed"));
            }
        }
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..desc
        };
        let mut staging = None;
        unsafe {
            d3d.device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
        }
        .map_err(|e| win_error("CreateTexture2D (NV12 staging)", &e))?;
        self.staging = staging;
        Ok(used)
    }

    fn input_sample(
        &mut self,
        frame: &YuvFrame,
        timestamp_us: u64,
    ) -> Result<IMFSample, CodecError> {
        let r = self.resolution;
        let (w, h) = (r.width as usize, r.height as usize);
        // SAFETY: buffers are locked before their memory is written and the
        // slices stay inside the sizes Media Foundation/D3D report.
        unsafe {
            let sample = MFCreateSample().map_err(|e| win_error("MFCreateSample", &e))?;
            let buffer = match self.mode {
                InputMode::SystemMemory | InputMode::DeviceManager => {
                    let buffer =
                        MFCreate2DMediaBuffer(r.width, r.height, MFVideoFormat_NV12.data1, false)
                            .map_err(|e| win_error("MFCreate2DMediaBuffer", &e))?;
                    let b2: IMF2DBuffer =
                        buffer.cast().map_err(|e| win_error("IMF2DBuffer", &e))?;
                    let mut scan = std::ptr::null_mut();
                    let mut pitch = 0i32;
                    b2.Lock2D(&mut scan, &mut pitch)
                        .map_err(|e| win_error("Lock2D", &e))?;
                    let pitch = pitch.unsigned_abs() as usize;
                    let len = pitch * h * 3 / 2;
                    if pitch >= w && !scan.is_null() {
                        let dst = std::slice::from_raw_parts_mut(scan, len);
                        nv12::write(frame, dst, pitch, pitch * h);
                    }
                    let _ = b2.Unlock2D();
                    if pitch < w {
                        return Err(backend_error(format!(
                            "NV12 buffer pitch {pitch} below width {w}"
                        )));
                    }
                    let contiguous = b2.GetContiguousLength().unwrap_or(len as u32);
                    buffer
                        .SetCurrentLength(contiguous)
                        .map_err(|e| win_error("SetCurrentLength", &e))?;
                    buffer
                }
                InputMode::Texture => {
                    let d3d = self
                        .d3d
                        .as_ref()
                        .ok_or_else(|| backend_error("no Direct3D device"))?;
                    let staging = self
                        .staging
                        .as_ref()
                        .ok_or_else(|| backend_error("no staging texture"))?;
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    let map_started = Instant::now();
                    d3d.context
                        .Map(staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
                        .map_err(|e| win_error("Map (staging)", &e))?;
                    self.last_map = map_started.elapsed();
                    let pitch = mapped.RowPitch as usize;
                    if pitch >= w && !mapped.pData.is_null() {
                        let dst = std::slice::from_raw_parts_mut(
                            mapped.pData.cast::<u8>(),
                            pitch * h * 3 / 2,
                        );
                        nv12::write(frame, dst, pitch, pitch * h);
                    }
                    d3d.context.Unmap(staging, 0);
                    let texture = &self.textures[self.next_texture % self.textures.len()];
                    self.next_texture += 1;
                    d3d.context.CopyResource(texture, staging);
                    let buffer =
                        MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)
                            .map_err(|e| win_error("MFCreateDXGISurfaceBuffer", &e))?;
                    if let Ok(b2) = buffer.cast::<IMF2DBuffer>() {
                        if let Ok(len) = b2.GetContiguousLength() {
                            let _ = buffer.SetCurrentLength(len);
                        }
                    }
                    buffer
                }
            };
            sample
                .AddBuffer(&buffer)
                .map_err(|e| win_error("AddBuffer", &e))?;
            sample
                .SetSampleTime((timestamp_us * 10) as i64)
                .map_err(|e| win_error("SetSampleTime", &e))?;
            sample
                .SetSampleDuration(self.frame_duration)
                .map_err(|e| win_error("SetSampleDuration", &e))?;
            Ok(sample)
        }
    }

    fn encode(
        &mut self,
        frame: &YuvFrame,
        timestamp_us: u64,
        force_keyframe: bool,
    ) -> Result<Option<EncodedFrame>, CodecError> {
        if force_keyframe {
            let ok = self.codec.as_ref().is_some_and(|c| {
                unsafe { c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)) }
                    .is_ok()
            });
            if !ok {
                self.counters.force_keyframe_errors += 1;
            }
        }
        let prepare_started = Instant::now();
        self.last_map = Duration::ZERO;
        let sample = self.input_sample(frame, timestamp_us)?;
        let encode_started = Instant::now();
        self.last_timestamp_us = timestamp_us;
        if self.events.is_some() {
            let deadline =
                Instant::now() + Duration::from_secs(if self.got_output { 2 } else { 5 });
            while self.need_input == 0 {
                if Instant::now() > deadline {
                    return Err(backend_error(
                        "the encoder asked for no input within the deadline",
                    ));
                }
                self.pump()?;
            }
            unsafe { self.transform.ProcessInput(0, &sample, 0) }
                .map_err(|e| win_error("ProcessInput", &e))?;
            self.need_input -= 1;
            let wait = if self.got_output {
                self.output_wait
            } else {
                Duration::from_secs(3)
            };
            let deadline = Instant::now() + wait;
            while self.pending.is_empty() && Instant::now() < deadline {
                self.pump()?;
            }
        } else {
            let mut input = unsafe { self.transform.ProcessInput(0, &sample, 0) };
            if matches!(&input, Err(e) if e.code() == MF_E_NOTACCEPTING) {
                self.drain_sync()?;
                input = unsafe { self.transform.ProcessInput(0, &sample, 0) };
            }
            input.map_err(|e| win_error("ProcessInput", &e))?;
            self.drain_sync()?;
        }
        self.counters.last_timing = EncodeTiming {
            prepare: encode_started.saturating_duration_since(prepare_started),
            map: self.last_map,
            encode: encode_started.elapsed(),
        };
        self.counters.max_queued = self.counters.max_queued.max(self.pending.len());
        let out = self.pending.pop_front();
        if out.is_none() {
            self.counters.empty_returns += 1;
        }
        Ok(out)
    }

    fn drain_sync(&mut self) -> Result<(), CodecError> {
        for _ in 0..16 {
            match self.pull_output()? {
                Pulled::NeedMore => return Ok(()),
                Pulled::Frame | Pulled::StreamChange => {}
            }
        }
        Ok(())
    }

    /// Handles at most one event of an async encoder.
    fn pump(&mut self) -> Result<(), CodecError> {
        let events = self
            .events
            .as_ref()
            .ok_or_else(|| backend_error("no event generator"))?;
        match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            Ok(event) => {
                let kind = unsafe { event.GetType() }
                    .map_err(|e| win_error("IMFMediaEvent::GetType", &e))?;
                let status = unsafe { event.GetStatus() }.unwrap_or_default();
                if status.is_err() {
                    return Err(backend_error(format!(
                        "event {kind} reported {}",
                        describe_code(status)
                    )));
                }
                match kind as i32 {
                    k if k == METransformNeedInput.0 => self.need_input += 1,
                    k if k == METransformHaveOutput.0 => {
                        for _ in 0..4 {
                            if !matches!(self.pull_output()?, Pulled::StreamChange) {
                                break;
                            }
                        }
                    }
                    k if k == METransformDrainComplete.0 => {}
                    k if k == MEError.0 => return Err(backend_error("MEError from the encoder")),
                    _ => self.counters.other_events += 1,
                }
            }
            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                std::thread::sleep(Duration::from_micros(100));
            }
            Err(e) => return Err(win_error("IMFMediaEventGenerator::GetEvent", &e)),
        }
        Ok(())
    }

    fn pull_output(&mut self) -> Result<Pulled, CodecError> {
        // SAFETY: the output structure owns at most one sample reference,
        // which is taken back out of the ManuallyDrop after the call.
        unsafe {
            let info = self
                .transform
                .GetOutputStreamInfo(0)
                .map_err(|e| win_error("GetOutputStreamInfo", &e))?;
            let provides = info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32
                != 0;
            let ours = if provides {
                None
            } else {
                let r = self.resolution;
                let size = info.cbSize.max(r.width * r.height * 3 / 2).max(1 << 20);
                let s = MFCreateSample().map_err(|e| win_error("MFCreateSample", &e))?;
                let b = MFCreateMemoryBuffer(size)
                    .map_err(|e| win_error("MFCreateMemoryBuffer", &e))?;
                s.AddBuffer(&b).map_err(|e| win_error("AddBuffer", &e))?;
                Some(s)
            };
            let mut out = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(ours),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let result = self.transform.ProcessOutput(0, &mut out, &mut status);
            let sample = ManuallyDrop::take(&mut out[0].pSample);
            drop(ManuallyDrop::take(&mut out[0].pEvents));
            match result {
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    return Ok(Pulled::NeedMore)
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.counters.stream_changes += 1;
                    let t = self
                        .transform
                        .GetOutputAvailableType(0, 0)
                        .map_err(|e| win_error("GetOutputAvailableType after stream change", &e))?;
                    self.transform
                        .SetOutputType(0, &t, 0)
                        .map_err(|e| win_error("SetOutputType after stream change", &e))?;
                    self.sequence_header = None;
                    return Ok(Pulled::StreamChange);
                }
                Err(e) => return Err(win_error("ProcessOutput", &e)),
                Ok(()) => {}
            }
            let sample = sample.ok_or_else(|| backend_error("ProcessOutput returned no sample"))?;
            let frame = self.encoded_frame(&sample)?;
            self.got_output = true;
            self.pending.push_back(frame);
            Ok(Pulled::Frame)
        }
    }

    fn encoded_frame(&mut self, sample: &IMFSample) -> Result<EncodedFrame, CodecError> {
        // SAFETY: the buffer is locked while its bytes are copied.
        let (mut data, timestamp_us, clean) = unsafe {
            let buffer = sample
                .ConvertToContiguousBuffer()
                .map_err(|e| win_error("ConvertToContiguousBuffer", &e))?;
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            buffer
                .Lock(&mut ptr, None, Some(&mut len))
                .map_err(|e| win_error("IMFMediaBuffer::Lock", &e))?;
            let data = if ptr.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(ptr, len as usize).to_vec()
            };
            let _ = buffer.Unlock();
            let ts = sample
                .GetSampleTime()
                .ok()
                .map_or(self.last_timestamp_us, |t| (t.max(0) / 10) as u64);
            let clean = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            (data, ts, clean)
        };
        if !(data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1])) {
            self.counters.not_annex_b += 1;
        }
        let types = h264::nal_unit_types(&data);
        let idr = types.contains(&h264::NAL_IDR);
        if idr != clean {
            self.counters.cleanpoint_mismatch += 1;
        }
        if idr && !types.contains(&h264::NAL_SPS) {
            if self.sequence_header.is_none() {
                self.sequence_header = self.read_sequence_header();
            }
            match &self.sequence_header {
                Some(header) => {
                    let mut with = header.clone();
                    with.extend_from_slice(&data);
                    data = with;
                    self.counters.sps_prepended += 1;
                }
                None => self.counters.idr_without_sps += 1,
            }
        }
        Ok(EncodedFrame {
            data,
            keyframe: idr,
            timestamp_us,
        })
    }

    fn read_sequence_header(&self) -> Option<Vec<u8>> {
        // SAFETY: the blob is copied into a buffer of the reported size.
        unsafe {
            let t = self.transform.GetOutputCurrentType(0).ok()?;
            let size = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()?;
            let mut buf = vec![0u8; size as usize];
            t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None)
                .ok()?;
            (!buf.is_empty()).then_some(buf)
        }
    }

    fn set_bitrate(&mut self, bps: u32) -> Result<(), CodecError> {
        let codec = self
            .codec
            .as_ref()
            .ok_or_else(|| backend_error("no ICodecAPI"))?;
        unsafe { codec.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bps)) }
            .map_err(|e| win_error("set mean bitrate", &e))
    }
}

enum Pulled {
    Frame,
    NeedMore,
    StreamChange,
}

impl Drop for Core {
    fn drop(&mut self) {
        // SAFETY: plain calls on live objects, on the worker thread.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}
