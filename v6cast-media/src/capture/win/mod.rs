//! Screen and window capture on Windows.
//!
//! A monitor is captured with DXGI Desktop Duplication ([`dda`]), which
//! draws nothing around the monitor; a window, and a monitor Desktop
//! Duplication cannot open (a rotated monitor, a failed duplication), with
//! Windows Graphics Capture ([`wgc`]), under which Windows 10 draws a yellow
//! border around the source.
//!
//! One thread per session owns the capture. Both methods hand over a BGRA
//! Direct3D 11 texture; the thread copies it to a staging texture, maps it
//! and converts it to I420 on the CPU with the conversion Linux uses. The
//! encoder then uploads the frame to its own GPU, so which GPU draws the
//! captured monitor does not matter. Frames leave through a bounded channel;
//! when the consumer is slow, new frames are dropped and counted.
//!
//! Windows sends far more frames than the stream uses (every pointer move,
//! with Desktop Duplication). Under a rate limit
//! ([`crate::capture::ScreenCapture::set_max_rate`]) each new image is still
//! copied on the GPU, which is cheap, but only the newest one is read into
//! memory and converted, when the next frame is due.

mod dda;
mod sources;
mod thumbs;
mod wgc;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

use super::throttle::{RateLimit, Throttle};
use super::{
    to_i420, CaptureCounters, CaptureError, CaptureInfo, CaptureRequest, CaptureSource,
    CapturedFrame, FrameClock, OutputSize, PixelLayout, RawImage,
};
use crate::scale::Resolution;

pub(crate) use sources::list_sources;
pub(crate) use thumbs::thumbnail;

/// Frames buffered between the capture thread and the consumer.
const QUEUE: usize = 4;
/// How long the capture thread waits for a frame before checking whether it
/// should stop.
const POLL: Duration = Duration::from_millis(100);
/// How often, and how long apart, the last error is offered to a full
/// queue.
const FAIL_TRIES: u32 = 50;
const FAIL_WAIT: Duration = Duration::from_millis(20);

pub(crate) struct Session {
    info: CaptureInfo,
    frames: Receiver<Result<CapturedFrame, CaptureError>>,
    counters: Arc<CaptureCounters>,
    output: Arc<Mutex<OutputSize>>,
    limit: RateLimit,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

type Ready = Result<CaptureInfo, CaptureError>;

impl Session {
    pub(crate) fn start(request: CaptureRequest) -> Result<Self, CaptureError> {
        let target = sources::resolve(&request)?;
        let (ready_tx, ready_rx) = mpsc::channel::<Ready>();
        let (frame_tx, frames) = mpsc::sync_channel(QUEUE);
        let counters = Arc::new(CaptureCounters::new());
        let output = Arc::new(Mutex::new(request.output));
        let stop = Arc::new(AtomicBool::new(false));
        let limit = RateLimit::default();
        let sink = Sink {
            clock: request
                .epoch
                .map(FrameClock::with_epoch)
                .unwrap_or_default(),
            output: Arc::clone(&output),
            frames: frame_tx,
            counters: Arc::clone(&counters),
            throttle: Throttle::new(limit.clone()),
        };
        let stop_in_thread = Arc::clone(&stop);
        let show_cursor = request.show_cursor;
        let force_wgc = request.force_graphics_capture;
        let thread = std::thread::Builder::new()
            .name("v6cast-capture".into())
            .spawn(move || {
                capture_thread(
                    target,
                    show_cursor,
                    force_wgc,
                    sink,
                    ready_tx,
                    stop_in_thread,
                )
            })
            .map_err(|e| CaptureError::Windows(e.to_string()))?;
        let info = ready_rx.recv().map_err(|_| CaptureError::Closed)??;
        Ok(Self {
            info,
            frames,
            counters,
            output,
            limit,
            stop,
            thread: Some(thread),
        })
    }

    pub(crate) fn info(&self) -> &CaptureInfo {
        &self.info
    }

    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Result<CapturedFrame, CaptureError> {
        match self.frames.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(CaptureError::Timeout),
            Err(RecvTimeoutError::Disconnected) => Err(CaptureError::Closed),
        }
    }

    pub(crate) fn dropped_frames(&self) -> u64 {
        self.counters.dropped()
    }

    pub(crate) fn counters(&self) -> Arc<CaptureCounters> {
        Arc::clone(&self.counters)
    }

    pub(crate) fn set_output(&self, output: OutputSize) {
        *self.output.lock().unwrap_or_else(|e| e.into_inner()) = output;
    }

    pub(crate) fn set_max_rate(&self, rate: Option<crate::FrameRate>) {
        self.limit.set(rate.map_or(0, |r| u32::from(r.fps())));
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn capture_thread(
    target: crate::capture::SourceEntry,
    show_cursor: bool,
    force_wgc: bool,
    mut sink: Sink,
    ready: mpsc::Sender<Ready>,
    stop: Arc<AtomicBool>,
) {
    let _com = ComThread::init();
    let mut info = CaptureInfo {
        source: target.kind,
        method: "",
        name: Some(target.label().to_owned()),
        node_id: None,
        size: target.size,
        border: None,
        fallback_reason: None,
        frame_interval: None,
    };
    let result = match target.kind {
        CaptureSource::Monitor if force_wgc => wgc::run(
            wgc::Target::Monitor(sources::hmonitor(target.id)),
            info,
            &ready,
            &mut sink,
            &stop,
            show_cursor,
        ),
        CaptureSource::Monitor => match dda::Duplication::open(&target) {
            Ok(duplication) => {
                info.method = dda::METHOD;
                info.border = Some(false);
                if ready.send(Ok(info)).is_err() {
                    return;
                }
                duplication.run(&mut sink, &stop, show_cursor)
            }
            Err(e) => {
                tracing::warn!("Desktop Duplication cannot capture this monitor ({e}); trying Windows Graphics Capture");
                info.fallback_reason = Some(e.to_string());
                wgc::run(
                    wgc::Target::Monitor(sources::hmonitor(target.id)),
                    info,
                    &ready,
                    &mut sink,
                    &stop,
                    show_cursor,
                )
            }
        },
        CaptureSource::Window => wgc::run(
            wgc::Target::Window(sources::hwnd(target.id)),
            info,
            &ready,
            &mut sink,
            &stop,
            show_cursor,
        ),
    };
    if let Err(e) = result {
        // Before `ready` was answered this reaches the caller; later, the
        // consumer gets it as the last item of the stream.
        if let Err(mpsc::SendError(Err(e))) = ready.send(Err(e)) {
            sink.fail(e);
        }
    }
}

/// COM (multithreaded apartment, which also serves WinRT) for the capture
/// thread, undone on drop.
struct ComThread(bool);

impl ComThread {
    fn init() -> Self {
        // SAFETY: plain call; balanced by CoUninitialize on drop when it
        // succeeded.
        Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for ComThread {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the successful CoInitializeEx of `init`.
            unsafe { CoUninitialize() };
        }
    }
}

fn win_error(what: &str, e: &windows::core::Error) -> CaptureError {
    CaptureError::Windows(format!("{what}: {}", crate::mf::describe(e)))
}

/// Where converted frames go.
struct Sink {
    clock: FrameClock,
    output: Arc<Mutex<OutputSize>>,
    frames: SyncSender<Result<CapturedFrame, CaptureError>>,
    counters: Arc<CaptureCounters>,
    throttle: Throttle,
}

impl Sink {
    /// How long until the next frame may be sent; zero: now.
    fn wait(&self) -> Duration {
        self.throttle.wait(Instant::now())
    }

    /// How long a capture method may wait for Windows: [`POLL`], or less
    /// when an image is waiting to be sent.
    fn timeout(&self, waiting: bool) -> Duration {
        if waiting {
            self.wait().min(POLL)
        } else {
            POLL
        }
    }

    /// Converts `image` and hands it to the consumer. `captured_at` stamps
    /// it; `started` is when the work on it began (reading it from the GPU),
    /// so the conversion time counts the copy too, as on Linux it counts
    /// reading the mapped buffer.
    fn emit(&mut self, image: &RawImage<'_>, captured_at: Instant, started: Instant) {
        self.throttle.sent(started);
        let output = *self.output.lock().unwrap_or_else(|e| e.into_inner());
        let result = output
            .for_source(image.size)
            .map_err(CaptureError::from)
            .and_then(|target| to_i420(image, target))
            .map(|frame| CapturedFrame {
                frame,
                source_size: image.size,
                timestamp_us: self.clock.stamp(captured_at),
            });
        if result.is_ok() {
            self.counters.on_converted(started.elapsed());
        }
        match self.frames.try_send(result) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => self.counters.on_dropped(),
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    /// Ends the stream with `error`. A full queue is given a second to make
    /// room: dropped, the error would leave the consumer only a closed
    /// stream, without the reason.
    fn fail(&self, error: CaptureError) {
        let mut item = Err(error);
        for _ in 0..FAIL_TRIES {
            match self.frames.try_send(item) {
                Err(TrySendError::Full(back)) => {
                    item = back;
                    std::thread::sleep(FAIL_WAIT);
                }
                Ok(()) | Err(TrySendError::Disconnected(_)) => return,
            }
        }
    }
}

/// A CPU-readable copy of captured textures, recreated when their size
/// changes.
#[derive(Default)]
struct Staging {
    texture: Option<(ID3D11Texture2D, Resolution)>,
}

impl Staging {
    /// The staging texture for images of `size`.
    fn get(
        &mut self,
        device: &ID3D11Device,
        size: Resolution,
    ) -> Result<ID3D11Texture2D, CaptureError> {
        if let Some((texture, have)) = &self.texture {
            if *have == size {
                return Ok(texture.clone());
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.width,
            Height: size.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: a filled description and a valid out-pointer.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(|e| win_error("CreateTexture2D (staging)", &e))?;
        let texture = texture
            .ok_or_else(|| CaptureError::Windows("CreateTexture2D returned nothing".into()))?;
        self.texture = Some((texture.clone(), size));
        Ok(texture)
    }
}

/// Maps `texture` (a staging texture of `size`) and hands its pixels and
/// row pitch to `read`.
fn read_mapped<R>(
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    size: Resolution,
    read: impl FnOnce(&[u8], usize) -> R,
) -> Result<R, CaptureError> {
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: a staging texture created with CPU read access.
    unsafe { context.Map(texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .map_err(|e| win_error("Map (staging)", &e))?;
    let pitch = mapped.RowPitch as usize;
    let row = size.width as usize * 4;
    let result = if mapped.pData.is_null() || pitch < row || size.height == 0 {
        Err(CaptureError::BadFrame(
            "the mapped capture texture is empty",
        ))
    } else {
        let len = pitch * (size.height as usize - 1) + row;
        // SAFETY: Map gives `RowPitch` bytes per row for every row of the
        // texture, readable until Unmap below.
        let pixels = unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, len) };
        Ok(read(pixels, pitch))
    };
    // SAFETY: balances the Map above; `pixels` is not used past this point.
    unsafe { context.Unmap(texture, 0) };
    result
}

/// The image a mapped BGRA texture holds.
fn bgra(pixels: &[u8], pitch: usize, size: Resolution) -> RawImage<'_> {
    RawImage {
        data: pixels,
        stride: pitch,
        size,
        layout: PixelLayout::Bgra,
    }
}
