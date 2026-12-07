//! What the machine is: Windows version, CPU, memory and GPUs.
//!
//! Nothing here reads the user or computer name.

use windows::core::{Interface, PCWSTR};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
};
use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};
use windows::Win32::System::Registry::{
    RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

use super::{describe, win_error};
use crate::codec::CodecError;

/// Windows, CPU and memory.
#[derive(Debug, Clone, Default)]
pub struct SystemInfo {
    /// For example "Windows 10 Pro" (Windows 11 still reports 10 here; see
    /// `build`).
    pub product: Option<String>,
    /// For example "24H2".
    pub display_version: Option<String>,
    /// For example "26100".
    pub build: Option<String>,
    /// Update build revision, for example 2605.
    pub ubr: Option<u32>,
    pub cpu: Option<String>,
    pub logical_processors: usize,
    pub memory_bytes: Option<u64>,
}

const CURRENT: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";

/// The Windows build number (19045, 22631, ...), from the registry.
pub fn build_number() -> Option<u32> {
    registry_string(CURRENT, "CurrentBuild")?
        .trim()
        .parse()
        .ok()
}

impl SystemInfo {
    pub fn collect() -> Self {
        const CPU: &str = r"HARDWARE\DESCRIPTION\System\CentralProcessor\0";
        let mut status = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        // SAFETY: status is a valid MEMORYSTATUSEX with dwLength set.
        let memory_bytes = unsafe { GlobalMemoryStatusEx(&mut status) }
            .ok()
            .map(|_| status.ullTotalPhys);
        Self {
            product: registry_string(CURRENT, "ProductName"),
            display_version: registry_string(CURRENT, "DisplayVersion"),
            build: registry_string(CURRENT, "CurrentBuild"),
            ubr: registry_dword(CURRENT, "UBR"),
            cpu: registry_string(CPU, "ProcessorNameString").map(|s| s.trim().to_string()),
            logical_processors: std::thread::available_parallelism().map_or(0, |n| n.get()),
            memory_bytes,
        }
    }

    /// "Windows 11" from build 22000 on, whatever ProductName says.
    pub fn os_line(&self) -> String {
        let build_number: Option<u32> = self.build.as_deref().and_then(|b| b.parse().ok());
        let mut product = self.product.clone().unwrap_or_else(|| "Windows".into());
        if build_number.is_some_and(|b| b >= 22000) && product.contains("Windows 10") {
            product = product.replace("Windows 10", "Windows 11");
        }
        let mut line = product;
        if let Some(v) = &self.display_version {
            line.push_str(&format!(" {v}"));
        }
        if let Some(b) = &self.build {
            line.push_str(&format!(" (build {b}"));
            if let Some(ubr) = self.ubr {
                line.push_str(&format!(".{ubr}"));
            }
            line.push(')');
        }
        line
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn registry_string(key: &str, value: &str) -> Option<String> {
    let (key, value) = (wide(key), wide(value));
    let mut buf = [0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: buf is writable for `size` bytes; strings are NUL-terminated.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if status.is_err() {
        return None;
    }
    let chars = (size as usize / 2).min(buf.len());
    let text = String::from_utf16_lossy(&buf[..chars]);
    Some(text.trim_end_matches('\0').to_string())
}

fn registry_dword(key: &str, value: &str) -> Option<u32> {
    let (key, value) = (wide(key), wide(value));
    let mut data = 0u32;
    let mut size = 4u32;
    // SAFETY: data is a writable u32.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut data as *mut u32).cast()),
            Some(&mut size),
        )
    };
    status.is_ok().then_some(data)
}

/// A monitor output of an adapter.
#[derive(Debug, Clone)]
pub struct Output {
    /// GDI device name, for example `\\.\DISPLAY1`.
    pub device: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: Option<u32>,
    pub attached_to_desktop: bool,
}

/// One DXGI adapter.
#[derive(Debug, Clone)]
pub struct Adapter {
    /// DXGI enumeration index (0 is the adapter of the primary monitor).
    pub index: u32,
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub subsys_id: u32,
    pub revision: u32,
    /// Locally unique id, how Media Foundation names an adapter.
    pub luid: u64,
    pub dedicated_video_memory: u64,
    pub shared_system_memory: u64,
    /// Microsoft Basic Render Driver and other software adapters.
    pub software: bool,
    /// User-mode driver version, for example "32.0.21013.1000".
    pub driver_version: Option<String>,
    pub outputs: Vec<Output>,
}

impl Adapter {
    /// "AMD", "NVIDIA", "Intel", "Microsoft" or the PCI vendor id.
    pub fn vendor(&self) -> String {
        match self.vendor_id {
            0x1002 | 0x1022 => "AMD".into(),
            0x10DE => "NVIDIA".into(),
            0x8086 => "Intel".into(),
            0x1414 => "Microsoft".into(),
            0x5143 => "Qualcomm".into(),
            id => format!("vendor 0x{id:04X}"),
        }
    }

    /// Short label for logs, for example "gpu0 NVIDIA GeForce GTX 1060 6GB".
    pub fn label(&self) -> String {
        format!("gpu{} {}", self.index, self.name)
    }

    pub(crate) fn dxgi(&self) -> Result<IDXGIAdapter1, CodecError> {
        // SAFETY: plain DXGI calls.
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.map_err(|e| win_error("CreateDXGIFactory1", &e))?;
        let mut i = 0;
        loop {
            let adapter = match unsafe { factory.EnumAdapters1(i) } {
                Ok(a) => a,
                Err(_) => break,
            };
            if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                if luid_value(desc.AdapterLuid) == self.luid {
                    return Ok(adapter);
                }
            }
            i += 1;
        }
        Err(super::backend_error(format!(
            "adapter {} (LUID {:#x}) is gone",
            self.name, self.luid
        )))
    }
}

pub(crate) fn luid_value(luid: windows::Win32::Foundation::LUID) -> u64 {
    (u64::from(luid.HighPart as u32) << 32) | u64::from(luid.LowPart)
}

pub(crate) fn luid_struct(value: u64) -> windows::Win32::Foundation::LUID {
    windows::Win32::Foundation::LUID {
        LowPart: value as u32,
        HighPart: (value >> 32) as i32,
    }
}

fn utf16_name(raw: &[u16]) -> String {
    let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    String::from_utf16_lossy(&raw[..end]).trim().to_string()
}

/// Every DXGI adapter, in DXGI order.
pub fn adapters() -> Result<Vec<Adapter>, CodecError> {
    // SAFETY: plain DXGI/GDI calls with valid out-structures.
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.map_err(|e| win_error("CreateDXGIFactory1", &e))?;
    let mut list = Vec::new();
    let mut index = 0;
    loop {
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(a) => a,
            Err(_) => break,
        };
        let desc = unsafe { adapter.GetDesc1() }
            .map_err(|e| super::backend_error(format!("adapter {index}: {}", describe(&e))))?;
        let driver_version = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }
            .ok()
            .map(|v| {
                let v = v as u64;
                format!(
                    "{}.{}.{}.{}",
                    v >> 48,
                    (v >> 32) & 0xffff,
                    (v >> 16) & 0xffff,
                    v & 0xffff
                )
            });
        let mut outputs = Vec::new();
        let mut o = 0;
        while let Ok(output) = unsafe { adapter.EnumOutputs(o) } {
            o += 1;
            let Ok(od) = (unsafe { output.GetDesc() }) else {
                continue;
            };
            let device = utf16_name(&od.DeviceName);
            let r = od.DesktopCoordinates;
            let mut mode = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let name = wide(&device);
            let refresh_hz = unsafe {
                EnumDisplaySettingsW(PCWSTR(name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode)
            }
            .as_bool()
            .then_some(mode.dmDisplayFrequency)
            .filter(|&hz| hz > 1);
            outputs.push(Output {
                device,
                width: (r.right - r.left).unsigned_abs(),
                height: (r.bottom - r.top).unsigned_abs(),
                refresh_hz,
                attached_to_desktop: od.AttachedToDesktop.as_bool(),
            });
        }
        list.push(Adapter {
            index,
            name: utf16_name(&desc.Description),
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            subsys_id: desc.SubSysId,
            revision: desc.Revision,
            luid: luid_value(desc.AdapterLuid),
            dedicated_video_memory: desc.DedicatedVideoMemory as u64,
            shared_system_memory: desc.SharedSystemMemory as u64,
            software: desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0,
            driver_version,
            outputs,
        });
        index += 1;
    }
    Ok(list)
}
