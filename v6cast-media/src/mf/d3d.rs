//! A Direct3D 11 device on a chosen adapter, shared with Media Foundation
//! through a DXGI device manager.

use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Media::MediaFoundation::{IMFDXGIDeviceManager, MFCreateDXGIDeviceManager};

use super::system::Adapter;
use super::win_error;
use crate::codec::CodecError;

pub(crate) struct D3d {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub manager: IMFDXGIDeviceManager,
    pub feature_level: D3D_FEATURE_LEVEL,
}

impl D3d {
    pub fn new(adapter: &Adapter) -> Result<Self, CodecError> {
        let dxgi = adapter.dxgi()?;
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device = None;
        let mut context = None;
        let mut feature_level = D3D_FEATURE_LEVEL::default();
        // SAFETY: valid out-pointers; the adapter outlives the call.
        unsafe {
            D3D11CreateDevice(
                &dxgi,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut feature_level),
                Some(&mut context),
            )
        }
        .map_err(|e| win_error("D3D11CreateDevice (video support)", &e))?;
        let device: ID3D11Device =
            device.ok_or_else(|| super::backend_error("D3D11CreateDevice returned no device"))?;
        let context: ID3D11DeviceContext =
            context.ok_or_else(|| super::backend_error("D3D11CreateDevice returned no context"))?;
        // Media Foundation uses the device from its own threads.
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            // SAFETY: plain call on a live interface.
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let mut token = 0u32;
        let mut manager = None;
        // SAFETY: valid out-pointers.
        unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager) }
            .map_err(|e| win_error("MFCreateDXGIDeviceManager", &e))?;
        let manager: IMFDXGIDeviceManager = manager
            .ok_or_else(|| super::backend_error("MFCreateDXGIDeviceManager returned nothing"))?;
        // SAFETY: device and token come from the calls above.
        unsafe { manager.ResetDevice(&device, token) }
            .map_err(|e| win_error("IMFDXGIDeviceManager::ResetDevice", &e))?;
        Ok(Self {
            device,
            context,
            manager,
            feature_level,
        })
    }

    pub fn feature_level_name(&self) -> String {
        let v = self.feature_level.0 as u32;
        format!("{}.{}", v >> 12, (v >> 8) & 0xf)
    }
}
