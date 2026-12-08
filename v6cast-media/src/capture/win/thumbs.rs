//! Still pictures of monitors and windows with GDI (see
//! [`crate::capture::thumbnail`]).

use std::ffi::c_void;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC,
    GetMonitorInfoW, ReleaseDC, SelectObject, SetBrushOrgEx, SetStretchBltMode, StretchBlt,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HALFTONE, HBITMAP, HDC, HGDIOBJ,
    MONITORINFO, SRCCOPY,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic};

use super::sources::{hmonitor, hwnd};
use crate::capture::thumbnail::{fit, from_bgrx, visible_part, Edges, Thumbnail};
use crate::capture::{CaptureError, CaptureSource, SourceEntry};
use crate::scale::Resolution;

/// Draws DirectComposition and GPU content too (Windows 8.1 and later); not
/// in the bindings.
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);

pub(crate) fn thumbnail(
    entry: &SourceEntry,
    max: Resolution,
) -> Result<Option<Thumbnail>, CaptureError> {
    match entry.kind {
        CaptureSource::Monitor => monitor(entry, max),
        CaptureSource::Window => window(entry, max),
    }
}

fn gdi_error(what: &str) -> CaptureError {
    CaptureError::NoSource(format!("cannot draw a thumbnail: {what} failed"))
}

fn edges(r: RECT) -> Edges {
    Edges {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

/// The screen's device context, given back when dropped.
struct ScreenDc(HDC);

impl ScreenDc {
    fn get() -> Result<Self, CaptureError> {
        // SAFETY: no window: the whole screen's DC.
        let dc = unsafe { GetDC(None) };
        if dc.is_invalid() {
            return Err(gdi_error("GetDC"));
        }
        Ok(Self(dc))
    }
}

impl Drop for ScreenDc {
    fn drop(&mut self) {
        // SAFETY: the DC GetDC(None) gave.
        unsafe { ReleaseDC(None, self.0) };
    }
}

/// A memory DC with a bitmap selected into it; both deleted when dropped.
struct MemoryDc {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
}

impl MemoryDc {
    fn new(screen: &ScreenDc, bitmap: HBITMAP) -> Result<Self, CaptureError> {
        // SAFETY: a DC like the screen's.
        let dc = unsafe { CreateCompatibleDC(Some(screen.0)) };
        if dc.is_invalid() {
            // SAFETY: the bitmap is ours and selected nowhere.
            unsafe {
                let _ = DeleteObject(bitmap.into());
            }
            return Err(gdi_error("CreateCompatibleDC"));
        }
        // SAFETY: both are ours; the old object is put back on drop.
        let old = unsafe { SelectObject(dc, bitmap.into()) };
        Ok(Self { dc, bitmap, old })
    }

    /// A bitmap as the screen's, `size` large.
    fn like_screen(screen: &ScreenDc, size: Resolution) -> Result<Self, CaptureError> {
        // SAFETY: a valid DC and a positive size.
        let bitmap =
            unsafe { CreateCompatibleBitmap(screen.0, size.width as i32, size.height as i32) };
        if bitmap.is_invalid() {
            return Err(gdi_error("CreateCompatibleBitmap"));
        }
        Self::new(screen, bitmap)
    }
}

impl Drop for MemoryDc {
    fn drop(&mut self) {
        // SAFETY: undoes `new`.
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Shrinks `width`×`height` pixels of `from`, at `(x, y)`, into a 32-bit
/// picture that fits in `max`.
fn shrink(
    screen: &ScreenDc,
    from: HDC,
    (x, y, width, height): (i32, i32, i32, i32),
    max: Resolution,
) -> Result<Option<Thumbnail>, CaptureError> {
    let size = fit(Resolution::new(width as u32, height as u32), max);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size.width as i32,
            // Negative: rows top to bottom.
            biHeight: -(size.height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    // SAFETY: a filled BITMAPINFO; `bits` receives the section's memory.
    let section =
        unsafe { CreateDIBSection(Some(screen.0), &info, DIB_RGB_COLORS, &mut bits, None, 0) }
            .map_err(|_| gdi_error("CreateDIBSection"))?;
    let target = MemoryDc::new(screen, section)?;
    // SAFETY: valid DCs; the rectangles lie inside their bitmaps.
    let drawn = unsafe {
        SetStretchBltMode(target.dc, HALFTONE);
        let _ = SetBrushOrgEx(target.dc, 0, 0, None);
        StretchBlt(
            target.dc,
            0,
            0,
            size.width as i32,
            size.height as i32,
            Some(from),
            x,
            y,
            width,
            height,
            SRCCOPY,
        )
    };
    if !drawn.as_bool() || bits.is_null() {
        return Err(gdi_error("StretchBlt"));
    }
    let len = size.area() as usize * 4;
    // SAFETY: a 32-bit top-down section of `size` holds `len` bytes, alive
    // while `target` is.
    let pixels = unsafe { std::slice::from_raw_parts(bits as *const u8, len) }.to_vec();
    drop(target);
    Ok(from_bgrx(pixels, size))
}

fn monitor(entry: &SourceEntry, max: Resolution) -> Result<Option<Thumbnail>, CaptureError> {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: a MONITORINFO with its size set.
    if !unsafe { GetMonitorInfoW(hmonitor(entry.id), &mut info) }.as_bool() {
        return Err(CaptureError::NoSource("the monitor is gone".into()));
    }
    let r = info.rcMonitor;
    let screen = ScreenDc::get()?;
    shrink(
        &screen,
        screen.0,
        (r.left, r.top, r.right - r.left, r.bottom - r.top),
        max,
    )
}

fn window(entry: &SourceEntry, max: Resolution) -> Result<Option<Thumbnail>, CaptureError> {
    let window = hwnd(entry.id);
    // SAFETY: a window handle; a gone window only fails the calls.
    if unsafe { IsIconic(window) }.as_bool() {
        return Ok(None);
    }
    let mut whole = RECT::default();
    // SAFETY: as above.
    unsafe { GetWindowRect(window, &mut whole) }.map_err(|_| gdi_error("GetWindowRect"))?;
    let mut frame = RECT::default();
    // SAFETY: a RECT of the size passed.
    let framed = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut frame as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        )
    };
    let frame = if framed.is_ok() { frame } else { whole };
    let Some(part) = visible_part(edges(whole), edges(frame)) else {
        return Ok(None);
    };
    let size = Resolution::new(
        (whole.right - whole.left) as u32,
        (whole.bottom - whole.top) as u32,
    );
    let screen = ScreenDc::get()?;
    let drawn = MemoryDc::like_screen(&screen, size)?;
    // SAFETY: a valid memory DC holding a bitmap of the window's size.
    if !unsafe { PrintWindow(window, drawn.dc, PW_RENDERFULLCONTENT) }.as_bool() {
        return Ok(None);
    }
    shrink(&screen, drawn.dc, part, max)
}
