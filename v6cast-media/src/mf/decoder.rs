//! H.264 decoding through Microsoft's decoder MFT: DXVA on a chosen adapter
//! when a Direct3D 11 device manager is given, software otherwise.
//!
//! Pictures come back as I420 in system memory (read back from the GPU in
//! DXVA mode), cropped to the size in the stream's SPS.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_TEXTURE2D_DESC};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, CODECAPI_AVDecVideoAcceleration_H264, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMF2DBuffer, IMFDXGIBuffer, IMFMediaType, IMFSample, IMFTransform,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFVideoInterlace_MixedInterlaceOrProgressive, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_E_TRANSFORM_TYPE_NOT_SET, MF_LOW_LATENCY,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SA_D3D11_AWARE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Variant::VARIANT;

use super::d3d::D3d;
use super::system::Adapter;
use super::{backend_error, describe, win_error, MfThread, Worker};
use crate::codec::{h264, nv12, CodecError, VideoDecoder};
use crate::frame::YuvFrame;
use crate::scale::Resolution;
use crate::Backend;

#[derive(Debug, Clone, Default)]
pub struct MfDecoderOptions {
    /// DXVA on this adapter; `None` decodes in software.
    pub adapter: Option<Adapter>,
}

/// What opening the decoder found and did.
#[derive(Debug, Clone)]
pub struct DecoderSetup {
    pub d3d11_aware: bool,
    /// Whether the Direct3D device manager was accepted (DXVA mode).
    pub d3d_manager: Option<Result<(), String>>,
    pub d3d_feature_level: Option<String>,
    /// `Ok` names the VARIANT type the decoder took (`VT_UI4` or `VT_BOOL`).
    pub low_latency: Result<&'static str, String>,
    /// `CODECAPI_AVDecVideoAcceleration_H264` as read back.
    pub acceleration: Option<String>,
    /// Whether an NV12 output type could be set before the first frame.
    pub output_at_open: Result<(), String>,
    pub open_time: Duration,
}

/// Details of one decode call.
#[derive(Debug, Clone, Copy, Default)]
pub struct DecodeInfo {
    /// Pictures the decoder produced during this call (the newest is
    /// returned, older ones are dropped).
    pub pictures: u32,
    /// Whether the last picture came in a Direct3D texture (DXVA) rather
    /// than system memory.
    pub dxva_output: Option<bool>,
    /// Stream changes since open (format renegotiations).
    pub stream_changes: u32,
    /// Size of the decoder's surfaces (aligned), when known.
    pub surface: Option<(u32, u32)>,
    pub pitch: Option<u32>,
    /// Time spent during this call copying pictures to system memory (the
    /// rest of the call is the decoder's own work).
    pub copy: Duration,
    /// Whether an access unit delimiter was sent after the access unit to
    /// get its picture (see [`NUDGE_VARIABLE`]).
    pub nudged: bool,
}

/// `V6CAST_DECODE_NUDGE=1`: when an access unit with a slice gives no
/// picture, send the decoder an access unit delimiter, which starts the next
/// access unit, so that it knows the picture is whole and gives it. (The
/// decoder reads a byte stream and finds where a picture ends itself; it
/// sometimes holds a picture until the next input, and the picture then
/// comes out with the next one's and is dropped. Waiting does not bring it,
/// and draining ends the stream: the next P frames are dropped.)
pub const NUDGE_VARIABLE: &str = "V6CAST_DECODE_NUDGE";

fn nudge_from_env() -> bool {
    let on = std::env::var_os(NUDGE_VARIABLE).is_some_and(|v| v == "1");
    if on {
        tracing::info!("nudging the decoder when a picture is held ({NUDGE_VARIABLE}=1)");
    }
    on
}

enum Job {
    Decode(Vec<u8>),
}

type Reply = Result<(Option<YuvFrame>, DecodeInfo), CodecError>;

pub struct MfDecoder {
    worker: Worker<Job, Reply>,
    setup: DecoderSetup,
    last: DecodeInfo,
}

impl MfDecoder {
    pub fn open(options: &MfDecoderOptions) -> Result<Self, CodecError> {
        let opts = options.clone();
        let (worker, setup) = Worker::spawn("v6cast-mf-decoder", move |ready, jobs, replies| {
            // DXVA decoding waits on Windows' timer like the hardware
            // encoders do.
            let _timer = opts.adapter.is_some().then(super::timer::FineTimer::new);
            let _mf = match MfThread::start() {
                Ok(m) => m,
                Err(e) => {
                    let _ = ready.send(Err(e));
                    return;
                }
            };
            let mut core = match Core::open(&opts) {
                Ok((core, setup)) => {
                    let _ = ready.send(Ok(setup));
                    core
                }
                Err(e) => {
                    let _ = ready.send(Err(e));
                    return;
                }
            };
            for Job::Decode(au) in jobs {
                if replies.send(core.decode(&au)).is_err() {
                    break;
                }
            }
        })?;
        Ok(Self {
            worker,
            setup,
            last: DecodeInfo::default(),
        })
    }

    pub fn setup(&self) -> &DecoderSetup {
        &self.setup
    }

    pub fn last_info(&self) -> DecodeInfo {
        self.last
    }

    pub fn decode_with_info(&mut self, access_unit: &[u8]) -> Reply {
        let (picture, info) = self.worker.call(Job::Decode(access_unit.to_vec()))??;
        self.last = info;
        Ok((picture, info))
    }
}

impl VideoDecoder for MfDecoder {
    fn backend(&self) -> Backend {
        Backend::MediaFoundation
    }

    fn decode(&mut self, access_unit: &[u8]) -> Result<Option<YuvFrame>, CodecError> {
        self.decode_with_info(access_unit).map(|(p, _)| p)
    }
}

struct Core {
    transform: IMFTransform,
    _d3d: Option<D3d>,
    sps_size: Option<Resolution>,
    surface: Option<(u32, u32)>,
    sample_time: i64,
    stream_changes: u32,
    pictures: VecDeque<YuvFrame>,
    dxva: Option<bool>,
    pitch: Option<u32>,
    stride: Option<u32>,
    copy: Duration,
    nudge: bool,
}

impl Core {
    fn open(options: &MfDecoderOptions) -> Result<(Core, DecoderSetup), CodecError> {
        let started = Instant::now();
        // SAFETY: COM calls on live objects from this thread.
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| win_error("CoCreateInstance(Microsoft H.264 decoder)", &e))?;
        let attrs = unsafe { transform.GetAttributes() }.ok();
        let d3d11_aware = attrs
            .as_ref()
            .and_then(|a| unsafe { a.GetUINT32(&MF_SA_D3D11_AWARE) }.ok())
            .unwrap_or(0)
            != 0;
        if let Some(a) = &attrs {
            let _ = unsafe { a.SetUINT32(&MF_LOW_LATENCY, 1) };
        }
        let mut d3d = None;
        let mut d3d_manager = None;
        if let Some(adapter) = &options.adapter {
            let device = D3d::new(adapter)?;
            let r = unsafe {
                transform.ProcessMessage(
                    MFT_MESSAGE_SET_D3D_MANAGER,
                    device.manager.as_raw() as usize,
                )
            };
            if let Err(e) = &r {
                return Err(win_error("MFT_MESSAGE_SET_D3D_MANAGER on the decoder", e));
            }
            d3d_manager = Some(Ok(()));
            d3d = Some(device);
        }
        let d3d_feature_level = d3d.as_ref().map(D3d::feature_level_name);
        let codec = transform.cast::<ICodecAPI>().ok();
        let low_latency = match &codec {
            // Microsoft's decoder wants VT_UI4, its encoder VT_BOOL; try both.
            Some(c) => {
                match unsafe { c.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(1u32)) } {
                    Ok(()) => Ok("VT_UI4"),
                    Err(first) => {
                        match unsafe {
                            c.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true))
                        } {
                            Ok(()) => Ok("VT_BOOL"),
                            Err(second) => Err(format!(
                                "VT_UI4: {}; VT_BOOL: {}",
                                describe(&first),
                                describe(&second)
                            )),
                        }
                    }
                }
            }
            None => Err("no ICodecAPI".into()),
        };
        let acceleration = codec.as_ref().and_then(|c| {
            unsafe { c.GetValue(&CODECAPI_AVDecVideoAcceleration_H264) }
                .ok()
                .and_then(|v| u32::try_from(&v).ok())
                .map(|v| v.to_string())
        });
        unsafe {
            let t: IMFMediaType =
                MFCreateMediaType().map_err(|e| win_error("MFCreateMediaType", &e))?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|_| t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264))
                .and_then(|_| {
                    t.SetUINT32(
                        &MF_MT_INTERLACE_MODE,
                        MFVideoInterlace_MixedInterlaceOrProgressive.0 as u32,
                    )
                })
                .map_err(|e| win_error("H.264 input type", &e))?;
            transform
                .SetInputType(0, &t, 0)
                .map_err(|e| win_error("SetInputType (H.264)", &e))?;
        }
        let mut core = Core {
            transform,
            _d3d: d3d,
            sps_size: None,
            surface: None,
            sample_time: 0,
            stream_changes: 0,
            pictures: VecDeque::new(),
            dxva: None,
            pitch: None,
            stride: None,
            copy: Duration::ZERO,
            nudge: nudge_from_env(),
        };
        // Some decoders only offer an output type once they have seen the
        // SPS; then the first ProcessOutput asks for it (handled in drain).
        let output_at_open = core.set_output_nv12().map_err(|e| e.to_string());
        unsafe {
            for (m, name) in [
                (MFT_MESSAGE_COMMAND_FLUSH, "FLUSH"),
                (MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, "BEGIN_STREAMING"),
                (MFT_MESSAGE_NOTIFY_START_OF_STREAM, "START_OF_STREAM"),
            ] {
                core.transform
                    .ProcessMessage(m, 0)
                    .map_err(|e| win_error(name, &e))?;
            }
        }
        let setup = DecoderSetup {
            d3d11_aware,
            d3d_manager,
            d3d_feature_level,
            low_latency,
            acceleration,
            output_at_open,
            open_time: started.elapsed(),
        };
        Ok((core, setup))
    }

    fn set_output_nv12(&mut self) -> Result<(), CodecError> {
        // SAFETY: COM calls on live objects.
        unsafe {
            let mut i = 0;
            while let Ok(t) = self.transform.GetOutputAvailableType(0, i) {
                i += 1;
                if t.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                    self.transform
                        .SetOutputType(0, &t, 0)
                        .map_err(|e| win_error("SetOutputType (NV12)", &e))?;
                    self.surface = t
                        .GetUINT64(&MF_MT_FRAME_SIZE)
                        .ok()
                        .map(|v| ((v >> 32) as u32, v as u32));
                    self.stride = t
                        .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                        .ok()
                        .map(|v| (v as i32).unsigned_abs())
                        .filter(|&v| v > 0);
                    return Ok(());
                }
                if i > 64 {
                    break;
                }
            }
        }
        Err(backend_error("the decoder offers no NV12 output"))
    }

    fn decode(&mut self, au: &[u8]) -> Reply {
        if let Some(size) = h264::sps_payloads(au)
            .into_iter()
            .find_map(h264::sps_resolution)
        {
            self.sps_size = Some(size);
        }
        let before = self.pictures.len();
        self.copy = Duration::ZERO;
        let time = self.sample_time;
        let sample = self.sample(au, time)?;
        self.sample_time += 166_666;
        self.input(&sample)?;
        self.drain()?;
        let nudged = self.pictures.len() == before && self.nudge && has_slice(au);
        if nudged {
            let delimiter = self.sample(&h264::ACCESS_UNIT_DELIMITER, time)?;
            self.input(&delimiter)?;
            self.drain()?;
        }
        let produced = (self.pictures.len() - before.min(self.pictures.len())) as u32;
        let newest = self.pictures.pop_back();
        self.pictures.clear();
        Ok((
            newest,
            DecodeInfo {
                pictures: produced,
                dxva_output: self.dxva,
                stream_changes: self.stream_changes,
                surface: self.surface,
                pitch: self.pitch,
                copy: self.copy,
                nudged,
            },
        ))
    }

    /// A sample holding `data`, stamped `time`.
    fn sample(&self, data: &[u8], time: i64) -> Result<IMFSample, CodecError> {
        // SAFETY: the buffer is locked while the data is copied in.
        unsafe {
            let buffer = MFCreateMemoryBuffer(data.len().max(1) as u32)
                .map_err(|e| win_error("MFCreateMemoryBuffer", &e))?;
            let mut ptr = std::ptr::null_mut();
            buffer
                .Lock(&mut ptr, None, None)
                .map_err(|e| win_error("IMFMediaBuffer::Lock", &e))?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            let _ = buffer.Unlock();
            buffer
                .SetCurrentLength(data.len() as u32)
                .map_err(|e| win_error("SetCurrentLength", &e))?;
            let sample = MFCreateSample().map_err(|e| win_error("MFCreateSample", &e))?;
            sample
                .AddBuffer(&buffer)
                .map_err(|e| win_error("AddBuffer", &e))?;
            let _ = sample.SetSampleTime(time);
            let _ = sample.SetSampleDuration(166_666);
            Ok(sample)
        }
    }

    /// Gives the decoder a sample, taking its output first if it is full.
    fn input(&mut self, sample: &IMFSample) -> Result<(), CodecError> {
        // SAFETY: plain calls on live objects, on the worker thread.
        let mut input = unsafe { self.transform.ProcessInput(0, sample, 0) };
        if matches!(&input, Err(e) if e.code() == MF_E_NOTACCEPTING) {
            self.drain()?;
            input = unsafe { self.transform.ProcessInput(0, sample, 0) };
        }
        input.map_err(|e| win_error("ProcessInput", &e))
    }

    fn drain(&mut self) -> Result<(), CodecError> {
        for _ in 0..32 {
            // SAFETY: as in the encoder: the output structure's sample
            // reference is taken back after the call.
            let (result, sample) = unsafe {
                let info = self
                    .transform
                    .GetOutputStreamInfo(0)
                    .map_err(|e| win_error("GetOutputStreamInfo", &e))?;
                let provides = info.dwFlags
                    & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32
                    != 0;
                let ours = if provides {
                    None
                } else {
                    let s = MFCreateSample().map_err(|e| win_error("MFCreateSample", &e))?;
                    let b = MFCreateMemoryBuffer(info.cbSize.max(1))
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
                (result, sample)
            };
            match result {
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e)
                    if e.code() == MF_E_TRANSFORM_STREAM_CHANGE
                        || e.code() == MF_E_TRANSFORM_TYPE_NOT_SET =>
                {
                    self.stream_changes += 1;
                    self.set_output_nv12()?;
                }
                Err(e) => return Err(win_error("ProcessOutput", &e)),
                Ok(()) => {
                    let sample =
                        sample.ok_or_else(|| backend_error("ProcessOutput returned no sample"))?;
                    let t = Instant::now();
                    let picture = self.read_picture(&sample)?;
                    self.copy += t.elapsed();
                    self.pictures.push_back(picture);
                }
            }
        }
        Ok(())
    }

    fn read_picture(&mut self, sample: &IMFSample) -> Result<YuvFrame, CodecError> {
        let (sw, sh) = self
            .surface
            .ok_or_else(|| backend_error("picture before an output type"))?;
        // SAFETY: buffers are locked while read, within the reported sizes.
        unsafe {
            let count = sample.GetBufferCount().unwrap_or(1);
            let buffer = if count == 1 {
                sample.GetBufferByIndex(0)
            } else {
                sample.ConvertToContiguousBuffer()
            }
            .map_err(|e| win_error("output buffer", &e))?;
            let dxgi = buffer.cast::<IMFDXGIBuffer>().ok();
            self.dxva = Some(dxgi.is_some());
            // Rows of the surface (for the UV plane offset): the texture
            // height in DXVA mode, the output type's height otherwise.
            let mut rows = sh as usize;
            if let Some(d) = &dxgi {
                let mut raw = std::ptr::null_mut();
                if d.GetResource(&ID3D11Texture2D::IID, &mut raw).is_ok() && !raw.is_null() {
                    let texture = ID3D11Texture2D::from_raw(raw);
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    texture.GetDesc(&mut desc);
                    rows = desc.Height as usize;
                }
            }
            let size = self
                .sps_size
                .filter(|s| s.width <= sw && s.height <= sh)
                .unwrap_or(Resolution::new(sw & !1, sh & !1));
            if let Ok(b2) = buffer.cast::<IMF2DBuffer>() {
                let mut scan = std::ptr::null_mut();
                let mut pitch = 0i32;
                b2.Lock2D(&mut scan, &mut pitch)
                    .map_err(|e| win_error("Lock2D", &e))?;
                let pitch = pitch.unsigned_abs() as usize;
                self.pitch = Some(pitch as u32);
                let len = pitch * rows * 3 / 2;
                let result = if scan.is_null() {
                    Err("null scanline".to_string())
                } else {
                    nv12::read(
                        std::slice::from_raw_parts(scan, len),
                        pitch,
                        pitch * rows,
                        size,
                    )
                };
                let _ = b2.Unlock2D();
                result.map_err(backend_error)
            } else {
                let mut ptr = std::ptr::null_mut();
                let mut len = 0u32;
                buffer
                    .Lock(&mut ptr, None, Some(&mut len))
                    .map_err(|e| win_error("IMFMediaBuffer::Lock", &e))?;
                let pitch = self.stride.unwrap_or(sw).max(sw) as usize;
                self.pitch = Some(pitch as u32);
                let result = if ptr.is_null() {
                    Err("null buffer".to_string())
                } else {
                    nv12::read(
                        std::slice::from_raw_parts(ptr, len as usize),
                        pitch,
                        pitch * rows,
                        size,
                    )
                };
                let _ = buffer.Unlock();
                result.map_err(backend_error)
            }
        }
    }
}

/// Whether the access unit holds a coded slice (NAL types 1 to 5), which
/// should give a picture.
fn has_slice(au: &[u8]) -> bool {
    h264::nal_unit_types(au)
        .iter()
        .any(|t| (1..=h264::NAL_IDR).contains(t))
}

impl Drop for Core {
    fn drop(&mut self) {
        // SAFETY: plain calls on a live object, on the worker thread.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }
}
