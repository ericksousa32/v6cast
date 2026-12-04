//! DXGI Desktop Duplication of one monitor.
//!
//! The duplication runs on a Direct3D 11 device of the GPU that drives the
//! monitor, as DXGI requires. Windows sends a frame when the desktop image
//! or the pointer changes; the image comes without the pointer, which is
//! drawn in here (see [`crate::capture::pointer`]), so the last image is
//! kept in memory for frames that only move the pointer.
//!
//! A changed image is copied to the staging texture at once (on the GPU) and
//! read into memory only when a frame is due under the rate limit, so a
//! burst of pointer moves and screen updates costs one read and one
//! conversion per frame sent.
//!
//! The duplication stops working ("access lost") on a display mode change,
//! while the secure desktop shows (UAC prompts, the lock screen) and around
//! full-screen exclusive programs; it is then opened again until it works
//! or the monitor has been gone for [`MONITOR_GONE`].

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO,
};

use super::{bgra, read_mapped, sources, win_error, Sink, Staging};
use crate::capture::pointer::{self, Canvas, PointerKind, PointerShape};
use crate::capture::{CaptureError, SourceEntry};
use crate::scale::Resolution;

pub(super) const METHOD: &str = "Desktop Duplication";

/// How long a monitor may be missing before the capture gives up on it.
const MONITOR_GONE: Duration = Duration::from_secs(5);
/// Pause between attempts to open the duplication again.
const RETRY: Duration = Duration::from_millis(250);

#[derive(Default)]
struct Pointer {
    shape: Option<PointerShape>,
    /// Top-left corner of the shape on the monitor.
    x: i32,
    y: i32,
    visible: bool,
}

pub(super) struct Duplication {
    target: SourceEntry,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: Staging,
    /// A newer desktop image waiting in the staging texture.
    staged: Option<(ID3D11Texture2D, Resolution)>,
    /// The last desktop image read, without the pointer: BGRA rows of
    /// `size.width * 4` bytes.
    desktop: Vec<u8>,
    size: Option<Resolution>,
    pointer: Pointer,
    /// When the newest change not yet sent was captured.
    pending: Option<Instant>,
}

/// The adapter and output that show `target`.
fn find_output(target: &SourceEntry) -> Result<(IDXGIAdapter1, IDXGIOutput), CaptureError> {
    let monitor = sources::hmonitor(target.id);
    // SAFETY: plain DXGI enumeration calls.
    unsafe {
        let factory: IDXGIFactory1 =
            CreateDXGIFactory1().map_err(|e| win_error("CreateDXGIFactory1", &e))?;
        let mut a = 0;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            a += 1;
            let mut o = 0;
            while let Ok(output) = adapter.EnumOutputs(o) {
                o += 1;
                let Ok(desc) = output.GetDesc() else { continue };
                let end = desc.DeviceName.iter().position(|&c| c == 0).unwrap_or(32);
                let name = String::from_utf16_lossy(&desc.DeviceName[..end]);
                if desc.Monitor == monitor || name == target.name {
                    return Ok((adapter, output));
                }
            }
        }
    }
    Err(CaptureError::NoSource(format!(
        "monitor {} is not among the GPUs' outputs",
        target.name
    )))
}

impl Duplication {
    pub(super) fn open(target: &SourceEntry) -> Result<Self, CaptureError> {
        let (adapter, output) = find_output(target)?;
        let mut device = None;
        let mut context = None;
        // SAFETY: valid out-pointers; the adapter outlives the call.
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|e| win_error("D3D11CreateDevice", &e))?;
        let device: ID3D11Device = device
            .ok_or_else(|| CaptureError::Windows("D3D11CreateDevice returned no device".into()))?;
        let context: ID3D11DeviceContext = context
            .ok_or_else(|| CaptureError::Windows("D3D11CreateDevice returned no context".into()))?;
        let output: IDXGIOutput1 = output
            .cast()
            .map_err(|e| win_error("IDXGIOutput1 (Desktop Duplication needs Windows 8)", &e))?;
        // SAFETY: a device on the output's own adapter, as DXGI requires.
        let duplication = unsafe { output.DuplicateOutput(&device) }
            .map_err(|e| win_error("DuplicateOutput", &e))?;
        // SAFETY: plain query on a live duplication.
        let desc = unsafe { duplication.GetDesc() };
        if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY
            && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED
        {
            return Err(CaptureError::Windows(
                "the monitor is rotated, and Desktop Duplication hands its image unrotated".into(),
            ));
        }
        Ok(Self {
            target: target.clone(),
            device,
            context,
            duplication,
            staging: Staging::default(),
            staged: None,
            desktop: Vec::new(),
            size: None,
            pointer: Pointer::default(),
            pending: None,
        })
    }

    /// Captures until `stop` is set or the monitor is gone.
    pub(super) fn run(
        mut self,
        sink: &mut Sink,
        stop: &AtomicBool,
        show_cursor: bool,
    ) -> Result<(), CaptureError> {
        while !stop.load(Ordering::Relaxed) {
            if let Err(lost) = self.step(sink, show_cursor) {
                if !self.reopen(&lost, stop)? {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Opens the duplication again after `reason`; false when `stop` was set
    /// meanwhile.
    fn reopen(&mut self, reason: &str, stop: &AtomicBool) -> Result<bool, CaptureError> {
        tracing::warn!("Desktop Duplication stopped ({reason}); opening it again");
        let started = Instant::now();
        let mut gone_since: Option<Instant> = None;
        let mut last_error = String::new();
        while !stop.load(Ordering::Relaxed) {
            match Self::open(&self.target) {
                Ok(mut fresh) => {
                    fresh.pointer = std::mem::take(&mut self.pointer);
                    *self = fresh;
                    tracing::info!(
                        "Desktop Duplication works again after {:.1} s",
                        started.elapsed().as_secs_f64()
                    );
                    return Ok(true);
                }
                Err(CaptureError::NoSource(message)) => {
                    let since = *gone_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= MONITOR_GONE {
                        return Err(CaptureError::NoSource(format!(
                            "the captured monitor is gone: {message}"
                        )));
                    }
                }
                Err(e) => {
                    gone_since = None;
                    let text = e.to_string();
                    if text != last_error {
                        tracing::warn!("Desktop Duplication cannot open yet: {text}");
                        last_error = text;
                    }
                }
            }
            std::thread::sleep(RETRY);
        }
        Ok(false)
    }

    /// Waits for a change (up to `POLL`, or until a frame is due) and
    /// sends a frame when one is due. An error means the duplication
    /// stopped working.
    fn step(&mut self, sink: &mut Sink, show_cursor: bool) -> Result<(), String> {
        self.acquire(sink, show_cursor)?;
        if self.pending.is_some() && sink.wait().is_zero() {
            self.flush(sink, show_cursor).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Takes the next frame from Windows, if one comes in time: the image
    /// goes to the staging texture, the pointer to `self.pointer`.
    fn acquire(&mut self, sink: &mut Sink, show_cursor: bool) -> Result<(), String> {
        let timeout = sink.timeout(self.pending.is_some());
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: valid out-pointers; every acquired frame is released below.
        match unsafe {
            self.duplication.AcquireNextFrame(
                timeout.as_micros().div_ceil(1000) as u32,
                &mut info,
                &mut resource,
            )
        } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(()),
            Err(e) => return Err(format!("AcquireNextFrame: {}", crate::mf::describe(&e))),
        }
        let captured_at = Instant::now();
        sink.counters.on_delivered();
        // The image is read when it changed, and the first time in any case:
        // a frame that only moves the pointer still holds the whole desktop.
        let desktop_changed =
            info.LastPresentTime != 0 || (self.size.is_none() && self.staged.is_none());
        let pointer_moved = info.LastMouseUpdateTime != 0;
        let copied = self.take_frame(&info, resource.take(), desktop_changed);
        // SAFETY: the frame acquired above; nothing from it is used after.
        let released = unsafe { self.duplication.ReleaseFrame() };
        let copied = copied.map_err(|e| e.to_string())?;
        released.map_err(|e| format!("ReleaseFrame: {}", crate::mf::describe(&e)))?;
        if pointer_moved {
            self.pointer.visible = info.PointerPosition.Visible.as_bool();
            self.pointer.x = info.PointerPosition.Position.x;
            self.pointer.y = info.PointerPosition.Position.y;
        }
        let changed = copied.is_some() || (pointer_moved && show_cursor);
        if let Some(staged) = copied {
            self.staged = Some(staged);
        }
        if changed {
            self.pending = Some(captured_at);
        }
        Ok(())
    }

    /// Reads the staged image, if any, and sends the desktop with the
    /// pointer.
    fn flush(&mut self, sink: &mut Sink, show_cursor: bool) -> Result<(), CaptureError> {
        let Some(captured_at) = self.pending.take() else {
            return Ok(());
        };
        let started = Instant::now();
        if let Some((staging, size)) = self.staged.take() {
            let desktop = &mut self.desktop;
            read_mapped(&self.context, &staging, size, |pixels, pitch| {
                let row = size.width as usize * 4;
                desktop.resize(row * size.height as usize, 0);
                for (y, out) in desktop.chunks_exact_mut(row).enumerate() {
                    out.copy_from_slice(&pixels[y * pitch..y * pitch + row]);
                }
            })?;
            sink.counters.on_copied(started.elapsed());
            self.size = Some(size);
        }
        self.send(sink, show_cursor, captured_at, started);
        Ok(())
    }

    /// While the frame is held: copies a changed desktop image to the
    /// staging texture and reads a new pointer shape.
    fn take_frame(
        &mut self,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        resource: Option<IDXGIResource>,
        desktop_changed: bool,
    ) -> Result<Option<(ID3D11Texture2D, Resolution)>, CaptureError> {
        if info.PointerShapeBufferSize > 0 {
            if let Err(e) = self.read_pointer_shape(info.PointerShapeBufferSize) {
                tracing::warn!("cannot read the pointer shape: {e}");
            }
        }
        let Some(resource) = resource.filter(|_| desktop_changed) else {
            return Ok(None);
        };
        let texture: ID3D11Texture2D = resource
            .cast()
            .map_err(|e| win_error("desktop image as a texture", &e))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: plain query and a copy between two textures of the same
        // size and format on this device.
        unsafe { texture.GetDesc(&mut desc) };
        let size = Resolution::new(desc.Width, desc.Height);
        let staging = self.staging.get(&self.device, size)?;
        unsafe { self.context.CopyResource(&staging, &texture) };
        Ok(Some((staging, size)))
    }

    fn read_pointer_shape(&mut self, size: u32) -> Result<(), CaptureError> {
        let mut data = vec![0u8; size as usize];
        let mut required = 0u32;
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        // SAFETY: a buffer of `size` bytes, as the call is told.
        unsafe {
            self.duplication.GetFramePointerShape(
                size,
                data.as_mut_ptr() as *mut c_void,
                &mut required,
                &mut info,
            )
        }
        .map_err(|e| win_error("GetFramePointerShape", &e))?;
        let kind = match info.Type {
            1 => PointerKind::Monochrome,
            2 => PointerKind::Color,
            4 => PointerKind::MaskedColor,
            _ => return Err(CaptureError::BadFrame("unknown pointer shape type")),
        };
        data.truncate(required.min(size) as usize);
        self.pointer.shape = Some(PointerShape {
            kind,
            width: info.Width,
            height: info.Height,
            pitch: info.Pitch as usize,
            data,
        });
        Ok(())
    }

    /// Sends the last desktop image, with the pointer drawn in.
    fn send(&mut self, sink: &mut Sink, show_cursor: bool, captured_at: Instant, started: Instant) {
        let Some(size) = self.size else { return };
        let stride = size.width as usize * 4;
        let shape = self
            .pointer
            .shape
            .as_ref()
            .filter(|_| show_cursor && self.pointer.visible);
        let mut canvas = Canvas {
            data: &mut self.desktop,
            stride,
            width: size.width,
            height: size.height,
        };
        let patch = shape.map(|s| pointer::draw(&mut canvas, s, self.pointer.x, self.pointer.y));
        sink.emit(&bgra(&self.desktop, stride, size), captured_at, started);
        if let Some(patch) = patch {
            let mut canvas = Canvas {
                data: &mut self.desktop,
                stride,
                width: size.width,
                height: size.height,
            };
            pointer::restore(&mut canvas, &patch);
        }
    }
}
