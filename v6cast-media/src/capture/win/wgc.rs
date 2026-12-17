//! Windows Graphics Capture of a window, or of a monitor that Desktop
//! Duplication cannot capture.
//!
//! Windows draws a yellow border around what this captures. Windows 11
//! lets a program ask for none (`GraphicsCaptureSession.IsBorderRequired`,
//! after `GraphicsCaptureAccess.RequestAccessAsync(Borderless)`); Windows 10
//! has no such setting, so there the border always shows.
//!
//! The frame pool is free-threaded: Windows signals new frames from its own
//! threads, and the capture thread takes the newest one and copies it to a
//! staging texture; it holds that frame until a frame is due under the rate
//! limit, then reads and converts it (frames that arrive meanwhile replace
//! it). A window that changes size gets the pool recreated at the new size;
//! a minimized window sends nothing until it is restored, and the host
//! repeats its last frame meanwhile.
//!
//! The capture ends when the window is gone. Windows says so with the
//! item's `Closed` event, but not for every window: an application closed
//! to the tray (a chat or game launcher) only hides its window, and File
//! Explorer keeps a closed window, cloaked, to use again. So the window is
//! also looked at on every turn, and the capture ends once it no longer
//! exists or has been hidden or cloaked for [`HIDDEN_FOR`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{IInspectable, Interface, HSTRING};
use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureAccess,
    GraphicsCaptureAccessKind, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus;
use windows::Win32::Foundation::{HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{IsWindow, IsWindowVisible};

use super::{bgra, read_mapped, win_error, Ready, Sink, Staging};
use crate::capture::{CaptureError, CaptureInfo, FrameInterval};
use crate::scale::Resolution;

pub(super) const METHOD: &str = "Windows Graphics Capture";

/// Buffers in the frame pool.
const BUFFERS: i32 = 2;

/// The shortest time between two frames asked of Windows. Windows 11 24H2
/// has the setting, and with its default a window playing a 60 fps video on
/// a 75 Hz monitor came at about 37 frames a second (every other refresh).
/// The capture paces frames to the stream's rate itself.
const FRAME_INTERVAL: Duration = Duration::from_millis(1);
const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

pub(super) enum Target {
    Window(HWND),
    Monitor(HMONITOR),
}

/// How long a shared window may stay out of sight before the capture ends: long
/// enough for an application that hides a window for a moment while it
/// redraws it, short enough that one closed to the tray ends the sharing.
const HIDDEN_FOR: Duration = Duration::from_millis(1500);

/// Watches a shared window: gone once it no longer exists, or once it has
/// stayed out of sight (hidden or cloaked) for [`HIDDEN_FOR`]. A minimized
/// window is still in sight.
#[derive(Default)]
struct WindowWatch {
    hidden_since: Option<Instant>,
}

impl WindowWatch {
    fn gone(&mut self, exists: bool, in_sight: bool, now: Instant) -> bool {
        if !exists {
            return true;
        }
        if in_sight {
            self.hidden_since = None;
            return false;
        }
        let since = *self.hidden_since.get_or_insert(now);
        now.saturating_duration_since(since) >= HIDDEN_FOR
    }

    /// Looks at `window` now.
    fn window_gone(&mut self, window: HWND) -> bool {
        // SAFETY: plain queries on a window handle; a stale handle is
        // answered with false, not an error.
        let (exists, visible) = unsafe {
            (
                IsWindow(Some(window)).as_bool(),
                IsWindowVisible(window).as_bool(),
            )
        };
        let in_sight = visible && !super::sources::is_cloaked(window);
        self.gone(exists, in_sight, Instant::now())
    }
}

fn item_for(target: &Target) -> Result<GraphicsCaptureItem, CaptureError> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(|e| win_error("GraphicsCaptureItem factory", &e))?;
    // SAFETY: handles from the source list; a window or monitor that is
    // gone only makes the call fail.
    unsafe {
        match target {
            Target::Window(window) => interop
                .CreateForWindow(*window)
                .map_err(|e| win_error("GraphicsCaptureItem for the window", &e)),
            Target::Monitor(monitor) => interop
                .CreateForMonitor(*monitor)
                .map_err(|e| win_error("GraphicsCaptureItem for the monitor", &e)),
        }
    }
}

/// A hardware Direct3D 11 device and its WinRT wrapper for the frame pool.
fn devices() -> Result<(ID3D11Device, ID3D11DeviceContext, IDirect3DDevice), CaptureError> {
    let mut device = None;
    let mut context = None;
    // SAFETY: valid out-pointers.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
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
    let dxgi: IDXGIDevice = device.cast().map_err(|e| win_error("IDXGIDevice", &e))?;
    // SAFETY: a live DXGI device.
    let wrapped = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
        .map_err(|e| win_error("CreateDirect3D11DeviceFromDXGIDevice", &e))?;
    let wrapped: IDirect3DDevice = wrapped
        .cast()
        .map_err(|e| win_error("IDirect3DDevice", &e))?;
    Ok((device, context, wrapped))
}

/// Asks Windows to capture without the yellow border. True when it agreed;
/// false on Windows 10, which always draws it, or when it refused.
fn turn_border_off(session: &GraphicsCaptureSession) -> bool {
    let has_setting = ApiInformation::IsPropertyPresent(
        &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
        &HSTRING::from("IsBorderRequired"),
    )
    .unwrap_or(false);
    if !has_setting {
        return false;
    }
    let allowed = GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
        .and_then(|request| request.join())
        .map(|status| status == AppCapabilityAccessStatus::Allowed);
    match allowed {
        Ok(true) => session.SetIsBorderRequired(false).is_ok(),
        Ok(false) => {
            tracing::info!("Windows did not allow capturing without the border");
            false
        }
        Err(e) => {
            tracing::info!(
                "cannot ask for a capture without the border: {}",
                crate::mf::describe(&e)
            );
            false
        }
    }
}

/// Asks Windows for frames as often as [`FRAME_INTERVAL`]; `None` where
/// Windows has no such setting (before Windows 11 24H2).
fn shorten_frame_interval(session: &GraphicsCaptureSession) -> Option<FrameInterval> {
    let duration = |t: TimeSpan| Duration::from_nanos(u64::try_from(t.Duration).unwrap_or(0) * 100);
    let default = duration(session.MinUpdateInterval().ok()?);
    let asked = TimeSpan {
        Duration: i64::try_from(FRAME_INTERVAL.as_nanos() / 100).unwrap_or(i64::MAX),
    };
    if let Err(e) = session.SetMinUpdateInterval(asked) {
        tracing::info!(
            "cannot shorten the frame interval: {}",
            crate::mf::describe(&e)
        );
    }
    let now = session.MinUpdateInterval().map_or(default, duration);
    tracing::info!(
        "frame interval: Windows' default {:.1} ms, now {:.1} ms",
        default.as_secs_f64() * 1000.0,
        now.as_secs_f64() * 1000.0
    );
    Some(FrameInterval { default, now })
}

fn resolution(size: SizeInt32) -> Option<Resolution> {
    let w = u32::try_from(size.Width).ok().filter(|&w| w > 0)?;
    let h = u32::try_from(size.Height).ok().filter(|&h| h > 0)?;
    Some(Resolution::new(w, h))
}

/// Captures `target` until `stop` is set or the source is gone. Answers
/// `ready` once the capture runs; an error after that is handed to the
/// consumer here, as the stream's last item.
pub(super) fn run(
    target: Target,
    mut info: CaptureInfo,
    ready: &mpsc::Sender<Ready>,
    sink: &mut Sink,
    stop: &AtomicBool,
    show_cursor: bool,
) -> Result<(), CaptureError> {
    if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
        return Err(CaptureError::Windows(
            "Windows Graphics Capture is not available (it needs Windows 10 1903 or later)".into(),
        ));
    }
    let item = item_for(&target)?;
    let (device, context, wrapped) = devices()?;
    let mut pool_size = item
        .Size()
        .map_err(|e| win_error("capture item size", &e))?;
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&wrapped, FORMAT, BUFFERS, pool_size)
        .map_err(|e| win_error("Direct3D11CaptureFramePool", &e))?;
    let session = pool
        .CreateCaptureSession(&item)
        .map_err(|e| win_error("CreateCaptureSession", &e))?;
    if session.SetIsCursorCaptureEnabled(show_cursor).is_err() && !show_cursor {
        tracing::warn!("this Windows version always captures the pointer");
    }
    let border_off = turn_border_off(&session);
    let frame_interval = shorten_frame_interval(&session);

    let (signal, arrived) = mpsc::sync_channel::<()>(1);
    pool.FrameArrived(
        &TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
            let _ = signal.try_send(());
            Ok(())
        }),
    )
    .map_err(|e| win_error("FrameArrived", &e))?;
    let closed = Arc::new(AtomicBool::new(false));
    let closed_in_handler = Arc::clone(&closed);
    item.Closed(
        &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
            closed_in_handler.store(true, Ordering::Relaxed);
            Ok(())
        }),
    )
    .map_err(|e| win_error("Closed", &e))?;
    session
        .StartCapture()
        .map_err(|e| win_error("StartCapture", &e))?;

    info.method = METHOD;
    info.border = Some(!border_off);
    info.frame_interval = frame_interval;
    info.size = resolution(pool_size).or(info.size);
    if ready.send(Ok(info)).is_err() {
        return Ok(());
    }

    let mut staging = Staging::default();
    // The newest frame, copied to the staging texture, until it is sent.
    let mut held: Option<Held> = None;
    let window = match target {
        Target::Window(window) => Some(window),
        Target::Monitor(_) => None,
    };
    let mut watch = WindowWatch::default();
    let result = loop {
        if stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        let window_gone = window.is_some_and(|w| watch.window_gone(w));
        let item_closed = closed.load(Ordering::Relaxed);
        if item_closed || window_gone {
            tracing::info!(
                item_closed,
                window_gone,
                "the captured window or monitor is gone"
            );
            break Err(CaptureError::NoSource(
                "the captured window or monitor is gone".into(),
            ));
        }
        match arrived.recv_timeout(sink.timeout(held.is_some())) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break Err(CaptureError::Closed),
        }
        // Only the newest frame is worth keeping.
        let mut newest = None;
        while let Ok(frame) = pool.TryGetNextFrame() {
            sink.counters.on_delivered();
            if let Some(older) = newest.replace(frame) {
                let _ = older.Close();
            }
        }
        if let Some(frame) = newest {
            let captured_at = Instant::now();
            let content = match copy_frame(&frame, &device, &context, &mut staging) {
                Ok((content, Some((texture, size)))) => {
                    let fresh = Held {
                        frame,
                        texture,
                        size,
                        captured_at,
                    };
                    if let Some(older) = held.replace(fresh) {
                        let _ = older.frame.Close();
                    }
                    content
                }
                Ok((content, None)) => {
                    let _ = frame.Close();
                    content
                }
                Err(e) => {
                    let _ = frame.Close();
                    break Err(e);
                }
            };
            if content != pool_size && resolution(content).is_some() {
                // The pool's buffers change: send what is held first.
                if let Some(h) = held.take() {
                    if let Err(e) = h.send(&context, sink) {
                        break Err(e);
                    }
                }
                pool_size = content;
                if let Err(e) = pool.Recreate(&wrapped, FORMAT, BUFFERS, pool_size) {
                    break Err(win_error("frame pool at the new size", &e));
                }
            }
        }
        if held.is_some() && sink.wait().is_zero() {
            if let Some(h) = held.take() {
                if let Err(e) = h.send(&context, sink) {
                    break Err(e);
                }
            }
        }
    };
    // The consumer learns why the capture ends before the session is
    // closed, which waits on Windows: the sharing ends at once.
    let result = match result {
        Err(e) => {
            sink.fail(e);
            Ok(())
        }
        ok => ok,
    };
    if let Some(h) = held {
        let _ = h.frame.Close();
    }
    let _ = session.Close();
    let _ = pool.Close();
    result
}

/// A frame copied to the staging texture, held until it is read.
struct Held {
    frame: Direct3D11CaptureFrame,
    texture: ID3D11Texture2D,
    size: Resolution,
    captured_at: Instant,
}

impl Held {
    /// Reads the staged image, converts it and sends it.
    fn send(self, context: &ID3D11DeviceContext, sink: &mut Sink) -> Result<(), CaptureError> {
        let started = Instant::now();
        let Held {
            frame,
            texture,
            size,
            captured_at,
        } = self;
        let result = read_mapped(context, &texture, size, |pixels, pitch| {
            // Mapping waited for the copy: the pool can have its buffer back
            // while the image is converted.
            let _ = frame.Close();
            sink.counters.on_copied(started.elapsed());
            sink.emit(&bgra(pixels, pitch, size), captured_at, started);
        });
        let _ = frame.Close();
        result
    }
}

/// Copies the picture of `frame` (its content box: the pool's texture may be
/// larger than the window) to the staging texture. Returns the content size
/// and, unless the content is empty, the staging texture and the image size.
fn copy_frame(
    frame: &Direct3D11CaptureFrame,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    staging: &mut Staging,
) -> Result<(SizeInt32, Option<(ID3D11Texture2D, Resolution)>), CaptureError> {
    let content = frame
        .ContentSize()
        .map_err(|e| win_error("frame content size", &e))?;
    let surface = frame
        .Surface()
        .map_err(|e| win_error("frame surface", &e))?;
    let access: IDirect3DDxgiInterfaceAccess = surface
        .cast()
        .map_err(|e| win_error("IDirect3DDxgiInterfaceAccess", &e))?;
    // SAFETY: the surface of a live frame.
    let texture: ID3D11Texture2D =
        unsafe { access.GetInterface() }.map_err(|e| win_error("frame texture", &e))?;
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: plain query.
    unsafe { texture.GetDesc(&mut desc) };
    let size = resolution(SizeInt32 {
        Width: content.Width.min(desc.Width as i32),
        Height: content.Height.min(desc.Height as i32),
    });
    let Some(size) = size else {
        return Ok((content, None));
    };
    let target = staging.get(device, size)?;
    let region = D3D11_BOX {
        left: 0,
        top: 0,
        front: 0,
        right: size.width,
        bottom: size.height,
        back: 1,
    };
    // SAFETY: both textures are BGRA on this device and the box lies within
    // each.
    unsafe { context.CopySubresourceRegion(&target, 0, 0, 0, 0, &texture, 0, Some(&region)) };
    Ok((content, Some((target, size))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_is_gone_once_destroyed_or_hidden_for_a_while() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut watch = WindowWatch::default();
        assert!(!watch.gone(true, true, at(0)));
        assert!(!watch.gone(true, false, at(100)), "hidden for a moment");
        assert!(!watch.gone(true, true, at(200)), "shown again");
        assert!(!watch.gone(true, false, at(300)));
        assert!(!watch.gone(true, false, at(1700)));
        assert!(watch.gone(true, false, at(1800)), "closed to the tray");
        assert!(
            WindowWatch::default().gone(false, false, at(0)),
            "destroyed"
        );
    }
}
