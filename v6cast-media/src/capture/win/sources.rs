//! The monitors and windows that can be captured.

use std::collections::HashMap;
use std::ffi::c_void;

use windows::core::{BOOL, PCWSTR};
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::{ERROR_SUCCESS, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, DEVMODEW, ENUM_CURRENT_SETTINGS,
    HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindow, GetWindowLongW, GetWindowTextLengthW, GetWindowTextW, IsIconic,
    IsWindowVisible, GWL_EXSTYLE, GW_OWNER, MONITORINFOF_PRIMARY, WS_EX_TOOLWINDOW,
};

use crate::capture::{
    tell_models_apart, CaptureError, CaptureRequest, CaptureSource, SourceEntry, SourceId,
};
use crate::scale::Resolution;

pub(crate) fn list_sources() -> Result<Vec<SourceEntry>, CaptureError> {
    let mut list = monitors();
    list.extend(windows());
    Ok(list)
}

/// The source a request names: its `source_id`, or the primary monitor.
pub(super) fn resolve(request: &CaptureRequest) -> Result<SourceEntry, CaptureError> {
    let list = list_sources()?;
    match request.source_id {
        Some(id) => list
            .into_iter()
            .find(|e| e.id == id && e.kind == request.source)
            .ok_or_else(|| {
                CaptureError::NoSource("the chosen monitor or window is no longer there".into())
            }),
        None => match request.source {
            CaptureSource::Monitor => list
                .into_iter()
                .find(|e| e.kind == CaptureSource::Monitor)
                .ok_or_else(|| CaptureError::NoSource("no monitor found".into())),
            CaptureSource::Window => Err(CaptureError::NoSource(
                "Windows has no dialog to pick a window: name the window to capture".into(),
            )),
        },
    }
}

pub(super) fn hmonitor(id: SourceId) -> HMONITOR {
    HMONITOR(id.0 as usize as *mut c_void)
}

pub(super) fn hwnd(id: SourceId) -> HWND {
    HWND(id.0 as usize as *mut c_void)
}

/// Whether the desktop window manager keeps `window` out of sight while it
/// exists and is "visible": on another virtual desktop, a suspended Store
/// app, or a window its application keeps for later (File Explorer's,
/// once closed).
pub(super) fn is_cloaked(window: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: `cloaked` is a u32 the size passed; a stale handle is an
    // error, not a fault.
    let read = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        )
    };
    read.is_ok() && cloaked != 0
}

fn wide_to_string(raw: &[u16]) -> String {
    let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    String::from_utf16_lossy(&raw[..end])
}

/// The current display mode's size of a monitor (`\\.\DISPLAY1`), in
/// pixels whatever the process's DPI awareness.
pub(super) fn mode_size(device: &str) -> Option<Resolution> {
    let name: Vec<u16> = device.encode_utf16().chain(Some(0)).collect();
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: NUL-terminated name and a sized DEVMODEW.
    unsafe { EnumDisplaySettingsW(PCWSTR(name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode) }
        .as_bool()
        .then(|| Resolution::new(mode.dmPelsWidth, mode.dmPelsHeight))
}

unsafe extern "system" fn monitor_found(
    monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    found: LPARAM,
) -> BOOL {
    // SAFETY: `found` is the Vec that `monitors` passes, alive for the call.
    let found = unsafe { &mut *(found.0 as *mut Vec<HMONITOR>) };
    found.push(monitor);
    BOOL(1)
}

fn monitors() -> Vec<SourceEntry> {
    let mut handles: Vec<HMONITOR> = Vec::new();
    // SAFETY: the callback only pushes into `handles`, which outlives the call.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(monitor_found),
            LPARAM(&mut handles as *mut Vec<HMONITOR> as isize),
        )
    };
    let models = monitor_models();
    let mut list: Vec<SourceEntry> = handles
        .into_iter()
        .filter_map(|handle| {
            let mut info = MONITORINFOEXW {
                monitorInfo: MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFOEXW>() as u32,
                    ..Default::default()
                },
                ..Default::default()
            };
            // SAFETY: a MONITORINFOEXW with its size set, as the call allows.
            unsafe { GetMonitorInfoW(handle, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO) }
                .as_bool()
                .then(|| {
                    let name = wide_to_string(&info.szDevice);
                    SourceEntry {
                        id: SourceId(handle.0 as usize as u64),
                        kind: CaptureSource::Monitor,
                        size: mode_size(&name),
                        model: models.get(&name).cloned(),
                        name,
                        primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
                        minimized: false,
                    }
                })
        })
        .collect();
    // Primary first; the others keep the system's order.
    list.sort_by_key(|e| !e.primary);
    tell_models_apart(&mut list);
    list
}

/// The monitors' names as they give them (`AOC 24G2W1G4`), by device name
/// (`\\.\DISPLAY1`). A monitor that gives none (often a laptop's own
/// panel) is left out.
fn monitor_models() -> HashMap<String, String> {
    let mut models = HashMap::new();
    let (mut paths, mut modes) = (0u32, 0u32);
    // SAFETY: two counters to fill.
    if unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths, &mut modes) }
        != ERROR_SUCCESS
    {
        return models;
    }
    let mut path_list = vec![DISPLAYCONFIG_PATH_INFO::default(); paths as usize];
    let mut mode_list = vec![DISPLAYCONFIG_MODE_INFO::default(); modes as usize];
    // SAFETY: the arrays hold the counts passed with them.
    let queried = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut paths,
            path_list.as_mut_ptr(),
            &mut modes,
            mode_list.as_mut_ptr(),
            None,
        )
    };
    if queried != ERROR_SUCCESS {
        return models;
    }
    path_list.truncate(paths as usize);
    for path in &path_list {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        // SAFETY: each header starts the struct its type and size name.
        let found = unsafe {
            DisplayConfigGetDeviceInfo(&mut source.header) == 0
                && DisplayConfigGetDeviceInfo(&mut target.header) == 0
        };
        if !found {
            continue;
        }
        let model = wide_to_string(&target.monitorFriendlyDeviceName)
            .trim()
            .to_owned();
        if !model.is_empty() {
            // A mirrored monitor shows one source on several: the first names it.
            models
                .entry(wide_to_string(&source.viewGdiDeviceName))
                .or_insert(model);
        }
    }
    models
}

unsafe extern "system" fn window_found(window: HWND, found: LPARAM) -> BOOL {
    // SAFETY: `found` is the Vec that `windows` passes, alive for the call.
    let found = unsafe { &mut *(found.0 as *mut Vec<HWND>) };
    found.push(window);
    BOOL(1)
}

/// Top-level windows a person would call windows: visible, titled, not
/// owned by another window, not tool windows, not hidden by the shell
/// (cloaked: other virtual desktops, suspended store apps).
fn windows() -> Vec<SourceEntry> {
    let mut handles: Vec<HWND> = Vec::new();
    // SAFETY: the callback only pushes into `handles`, which outlives the call.
    let _ = unsafe {
        EnumWindows(
            Some(window_found),
            LPARAM(&mut handles as *mut Vec<HWND> as isize),
        )
    };
    handles
        .into_iter()
        .filter_map(|window| {
            // SAFETY: plain queries on a window handle; a window that closed
            // in the meantime only makes them fail.
            unsafe {
                if !IsWindowVisible(window).as_bool() || GetWindowTextLengthW(window) == 0 {
                    return None;
                }
                if GetWindow(window, GW_OWNER).is_ok_and(|owner| !owner.is_invalid()) {
                    return None;
                }
                if GetWindowLongW(window, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0 {
                    return None;
                }
                if is_cloaked(window) {
                    return None;
                }
                let mut title = vec![0u16; GetWindowTextLengthW(window) as usize + 1];
                let len = GetWindowTextW(window, &mut title);
                let name = wide_to_string(&title[..len.max(0) as usize]);
                if name.trim().is_empty() {
                    return None;
                }
                let mut bounds = RECT::default();
                let size = DwmGetWindowAttribute(
                    window,
                    DWMWA_EXTENDED_FRAME_BOUNDS,
                    &mut bounds as *mut RECT as *mut c_void,
                    std::mem::size_of::<RECT>() as u32,
                )
                .ok()
                .and_then(|()| {
                    let w = u32::try_from(bounds.right - bounds.left).ok()?;
                    let h = u32::try_from(bounds.bottom - bounds.top).ok()?;
                    (w > 0 && h > 0).then(|| Resolution::new(w, h))
                });
                let minimized = IsIconic(window).as_bool();
                Some(SourceEntry {
                    id: SourceId(window.0 as usize as u64),
                    kind: CaptureSource::Window,
                    name,
                    model: None,
                    size: if minimized { None } else { size },
                    primary: false,
                    minimized,
                })
            }
        })
        .collect()
}
