//! The H.264 transforms (MFTs) Media Foundation offers.

use windows::core::{GUID, PWSTR};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, MFCreateAttributes, MFMediaType_Video, MFTEnum2, MFTEnumEx,
    MFT_ENUM_HARDWARE_URL_Attribute, MFT_ENUM_HARDWARE_VENDOR_ID_Attribute,
    MFT_FRIENDLY_NAME_Attribute, MFT_INPUT_TYPES_Attributes, MFT_OUTPUT_TYPES_Attributes,
    MFT_TRANSFORM_CLSID_Attribute, MFVideoFormat_H264, MF_TRANSFORM_FLAGS_Attribute,
    MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_ADAPTER_LUID, MFT_ENUM_FLAG,
    MFT_ENUM_FLAG_ALL, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO,
};
use windows::Win32::System::Com::CoTaskMemFree;

use super::system::Adapter;
use super::{backend_error, describe};
use crate::codec::CodecError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransformKind {
    /// Raw video in, H.264 out.
    Encoder,
    /// H.264 in, raw video out.
    Decoder,
}

/// Which transforms to list.
#[derive(Debug, Clone, Copy)]
pub enum Scope<'a> {
    /// Hardware transforms of one adapter (MFTEnum2 with the adapter LUID).
    Adapter(&'a Adapter),
    /// Synchronous software transforms (Microsoft's own, for example).
    Software,
    /// Everything registered, hardware and software, as MFTEnumEx lists it.
    All,
}

/// One transform as listed.
#[derive(Debug, Clone)]
pub struct TransformInfo {
    pub name: String,
    pub clsid: GUID,
    pub hardware: bool,
    pub asynchronous: bool,
    /// For example "VEN_10DE".
    pub vendor: Option<String>,
    pub hardware_url: Option<String>,
    pub input_types: Vec<String>,
    pub output_types: Vec<String>,
    /// `MF_TRANSFORM_FLAGS_Attribute`.
    pub flags: u32,
    /// How the adapter LUID was passed to MFTEnum2 (`blob` or `uint64`), for
    /// adapter scopes.
    pub luid_attribute: Option<&'static str>,
}

impl TransformInfo {
    pub fn clsid_text(&self) -> String {
        format!("{{{:?}}}", self.clsid)
    }
}

/// Name for a media subtype GUID: its FourCC when it is one, else the GUID.
pub fn subtype_name(g: &GUID) -> String {
    const BASE: (u16, u16, [u8; 8]) = (
        0x0000,
        0x0010,
        [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71],
    );
    if (g.data2, g.data3, g.data4) == BASE {
        match g.data1 {
            20 => return "RGB24".into(),
            21 => return "ARGB32".into(),
            22 => return "RGB32".into(),
            _ => {}
        }
        let bytes = g.data1.to_le_bytes();
        if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
            return String::from_utf8_lossy(&bytes).trim().to_string();
        }
        return format!("0x{:08X}", g.data1);
    }
    format!("{{{g:?}}}")
}

fn category(kind: TransformKind) -> GUID {
    match kind {
        TransformKind::Encoder => MFT_CATEGORY_VIDEO_ENCODER,
        TransformKind::Decoder => MFT_CATEGORY_VIDEO_DECODER,
    }
}

fn h264_filter() -> MFT_REGISTER_TYPE_INFO {
    MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    }
}

/// Takes ownership of an MFTEnum array.
///
/// SAFETY: `array` and `count` come from MFTEnumEx/MFTEnum2.
unsafe fn take_activates(array: *mut Option<IMFActivate>, count: u32) -> Vec<IMFActivate> {
    if array.is_null() {
        return Vec::new();
    }
    let list = unsafe { std::slice::from_raw_parts_mut(array, count as usize) }
        .iter_mut()
        .filter_map(Option::take)
        .collect();
    unsafe { CoTaskMemFree(Some(array as *const _)) };
    list
}

/// The activation objects for `kind` in `scope`, with how the LUID was passed.
pub(crate) fn activates(
    kind: TransformKind,
    scope: Scope<'_>,
) -> Result<(Vec<IMFActivate>, Option<&'static str>), CodecError> {
    let filter = h264_filter();
    let (input, output) = match kind {
        TransformKind::Encoder => (None, Some(&filter as *const _)),
        TransformKind::Decoder => (Some(&filter as *const _), None),
    };
    let mut array: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    match scope {
        Scope::Adapter(adapter) => {
            let luid = super::system::luid_struct(adapter.luid);
            let flags = MFT_ENUM_FLAG(
                MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_ASYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
            );
            let mut last = None;
            for how in ["blob", "uint64"] {
                let mut attrs: Option<IMFAttributes> = None;
                // SAFETY: valid out-pointer.
                unsafe { MFCreateAttributes(&mut attrs, 1) }
                    .map_err(|e| super::win_error("MFCreateAttributes", &e))?;
                let attrs =
                    attrs.ok_or_else(|| backend_error("MFCreateAttributes gave nothing"))?;
                // SAFETY: the blob is the 8-byte LUID struct.
                let set = unsafe {
                    if how == "blob" {
                        let bytes = std::slice::from_raw_parts(
                            (&luid as *const windows::Win32::Foundation::LUID).cast::<u8>(),
                            std::mem::size_of_val(&luid),
                        );
                        attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, bytes)
                    } else {
                        attrs.SetUINT64(&MFT_ENUM_ADAPTER_LUID, adapter.luid)
                    }
                };
                if let Err(e) = set {
                    last = Some(describe(&e));
                    continue;
                }
                // SAFETY: out-pointers valid; filters live through the call.
                match unsafe {
                    MFTEnum2(
                        category(kind),
                        flags,
                        input,
                        output,
                        &attrs,
                        &mut array,
                        &mut count,
                    )
                } {
                    Ok(()) => {
                        let list = unsafe { take_activates(array, count) };
                        return Ok((list, Some(how)));
                    }
                    Err(e) => last = Some(describe(&e)),
                }
            }
            Err(backend_error(format!(
                "MFTEnum2 for {}: {}",
                adapter.label(),
                last.unwrap_or_default()
            )))
        }
        Scope::Software | Scope::All => {
            let flags = match scope {
                Scope::Software => MFT_ENUM_FLAG(
                    MFT_ENUM_FLAG_SYNCMFT.0
                        | MFT_ENUM_FLAG_LOCALMFT.0
                        | MFT_ENUM_FLAG_SORTANDFILTER.0,
                ),
                _ => MFT_ENUM_FLAG_ALL,
            };
            // SAFETY: out-pointers valid; filters live through the call.
            unsafe { MFTEnumEx(category(kind), flags, input, output, &mut array, &mut count) }
                .map_err(|e| super::win_error("MFTEnumEx", &e))?;
            Ok((unsafe { take_activates(array, count) }, None))
        }
    }
}

fn string_attr(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut text = PWSTR::null();
    let mut len = 0u32;
    // SAFETY: GetAllocatedString hands back a CoTaskMem string we free.
    unsafe {
        attrs.GetAllocatedString(key, &mut text, &mut len).ok()?;
        let s = text.to_string().ok();
        CoTaskMemFree(Some(text.0 as *const _));
        s
    }
}

fn type_list(attrs: &IMFAttributes, key: &GUID) -> Vec<String> {
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut size = 0u32;
    // SAFETY: GetAllocatedBlob hands back a CoTaskMem block we free; it holds
    // MFT_REGISTER_TYPE_INFO entries.
    unsafe {
        if attrs.GetAllocatedBlob(key, &mut ptr, &mut size).is_err() || ptr.is_null() {
            return Vec::new();
        }
        let n = size as usize / std::mem::size_of::<MFT_REGISTER_TYPE_INFO>();
        let entries = std::slice::from_raw_parts(ptr.cast::<MFT_REGISTER_TYPE_INFO>(), n);
        let mut names: Vec<String> = entries
            .iter()
            .map(|t| subtype_name(&t.guidSubtype))
            .collect();
        CoTaskMemFree(Some(ptr as *const _));
        names.dedup();
        names
    }
}

pub(crate) fn describe_activate(
    activate: &IMFActivate,
    luid_attribute: Option<&'static str>,
) -> TransformInfo {
    // SAFETY: attribute reads on a live object.
    let flags = unsafe { activate.GetUINT32(&MF_TRANSFORM_FLAGS_Attribute) }.unwrap_or(0) as i32;
    TransformInfo {
        name: string_attr(activate, &MFT_FRIENDLY_NAME_Attribute)
            .unwrap_or_else(|| "(no name)".into()),
        clsid: unsafe { activate.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) }.unwrap_or_default(),
        hardware: flags & MFT_ENUM_FLAG_HARDWARE.0 != 0,
        asynchronous: flags & MFT_ENUM_FLAG_ASYNCMFT.0 != 0,
        vendor: string_attr(activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute),
        hardware_url: string_attr(activate, &MFT_ENUM_HARDWARE_URL_Attribute),
        input_types: type_list(activate, &MFT_INPUT_TYPES_Attributes),
        output_types: type_list(activate, &MFT_OUTPUT_TYPES_Attributes),
        flags: flags as u32,
        luid_attribute,
    }
}

/// The H.264 `kind` transforms in `scope`.
pub fn transforms(kind: TransformKind, scope: Scope<'_>) -> Result<Vec<TransformInfo>, CodecError> {
    let (list, how) = activates(kind, scope)?;
    Ok(list.iter().map(|a| describe_activate(a, how)).collect())
}

/// The activation object of the transform with `clsid` in `scope`.
pub(crate) fn find(
    kind: TransformKind,
    scope: Scope<'_>,
    clsid: &GUID,
) -> Result<(IMFActivate, TransformInfo), CodecError> {
    let (list, how) = activates(kind, scope)?;
    for a in list {
        let info = describe_activate(&a, how);
        if info.clsid == *clsid {
            return Ok((a, info));
        }
    }
    Err(backend_error(format!(
        "no transform {{{clsid:?}}} in this scope"
    )))
}
