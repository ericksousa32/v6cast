//! Small H.264 bitstream helpers shared by the backends (pure, no I/O).

use crate::scale::Resolution;

pub mod syntax;

/// NAL unit type of an IDR slice.
pub const NAL_IDR: u8 = 5;
/// NAL unit type of a sequence parameter set.
pub const NAL_SPS: u8 = 7;
/// NAL unit type of a picture parameter set.
pub const NAL_PPS: u8 = 8;
/// NAL unit type of an access unit delimiter.
pub const NAL_AUD: u8 = 9;

/// An access unit delimiter that allows any slice type
/// (`primary_pic_type` 7), with a 4-byte start code.
pub const ACCESS_UNIT_DELIMITER: [u8; 6] = [0, 0, 0, 1, NAL_AUD, 0xf0];

/// NAL unit header bytes in an Annex B buffer, in order. Accepts 3- and
/// 4-byte start codes and ignores bytes before the first start code.
pub fn nal_headers(annex_b: &[u8]) -> Vec<u8> {
    let mut headers = Vec::new();
    let mut i = 0;
    while i + 3 <= annex_b.len() {
        if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            if let Some(&header) = annex_b.get(i + 3) {
                headers.push(header);
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    headers
}

/// NAL unit types in an Annex B buffer, in order (see [`nal_headers`]).
pub fn nal_unit_types(annex_b: &[u8]) -> Vec<u8> {
    nal_headers(annex_b).iter().map(|h| h & 0x1f).collect()
}

/// The NAL units of an access unit in a few characters, for diagnostics:
/// their types in order, a run of one type as `TYPExCOUNT`, and `n` after a
/// type whose `nal_ref_idc` is 0 (`"9 7 8 5x2"`, `"1n 12"`).
pub fn describe_nal_units(annex_b: &[u8]) -> String {
    let mut parts: Vec<(String, usize)> = Vec::new();
    for header in nal_headers(annex_b) {
        let mut name = (header & 0x1f).to_string();
        if header & 0x60 == 0 {
            name.push('n');
        }
        match parts.last_mut() {
            Some((last, count)) if *last == name => *count += 1,
            _ => parts.push((name, 1)),
        }
    }
    parts
        .into_iter()
        .map(|(name, count)| {
            if count > 1 {
                format!("{name}x{count}")
            } else {
                name
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// True when the access unit contains an IDR slice.
pub fn is_idr(annex_b: &[u8]) -> bool {
    nal_unit_types(annex_b).contains(&NAL_IDR)
}

/// Payloads (after the one-byte NAL header) of the SPS NAL units in an Annex B
/// buffer. A payload runs to the next start code, so it may end with the zero
/// byte of a following 4-byte start code, which the SPS parser never reaches.
pub fn sps_payloads(annex_b: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= annex_b.len() {
        if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .filter(|(_, &h)| annex_b.get(h).is_some_and(|b| b & 0x1f == NAL_SPS))
        .map(|(n, &h)| {
            let end = starts.get(n + 1).map_or(annex_b.len(), |next| next - 3);
            &annex_b[h + 1..end.max(h + 1)]
        })
        .collect()
}

/// Every NAL unit in an Annex B buffer, in order: its type and its payload
/// (after the one-byte header, up to the next start code; it may end with the
/// zero byte of a following 4-byte start code).
pub fn nal_units(annex_b: &[u8]) -> Vec<(u8, &[u8])> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= annex_b.len() {
        if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .filter_map(|(n, &h)| {
            let header = *annex_b.get(h)?;
            let end = starts.get(n + 1).map_or(annex_b.len(), |next| next - 3);
            Some((header & 0x1f, &annex_b[h + 1..end.max(h + 1)]))
        })
        .collect()
}

/// What an SPS says about the stream's profile and level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpsProfile {
    /// 66 Baseline, 77 Main, 100 High...
    pub profile_idc: u8,
    /// `constraint_set0_flag` (bit 7) to `constraint_set5_flag` (bit 2).
    pub constraint_flags: u8,
    /// Level times ten: 31 is level 3.1.
    pub level_idc: u8,
}

impl SpsProfile {
    /// The name of the profile, Constrained Baseline told apart.
    pub fn name(&self) -> &'static str {
        match self.profile_idc {
            66 if self.constraint_flags & 0x40 != 0 => "Constrained Baseline",
            66 => "Baseline",
            77 => "Main",
            88 => "Extended",
            100 => "High",
            110 => "High 10",
            122 => "High 4:2:2",
            244 => "High 4:4:4",
            _ => "other",
        }
    }
}

/// Profile, constraint flags and level of an SPS (its first three bytes).
pub fn sps_profile(payload: &[u8]) -> Option<SpsProfile> {
    Some(SpsProfile {
        profile_idc: *payload.first()?,
        constraint_flags: *payload.get(1)?,
        level_idc: *payload.get(2)?,
    })
}

/// Whether a PPS selects CABAC (`entropy_coding_mode_flag`, H.264 7.3.2.2).
/// `payload` starts after the NAL header.
pub fn pps_cabac(payload: &[u8]) -> Option<bool> {
    let mut r = BitReader::new(payload);
    r.ue()?; // pic_parameter_set_id
    r.ue()?; // seq_parameter_set_id
    Some(r.bit()? == 1)
}

/// Picture size an SPS describes (H.264 7.3.2.1.1 and 7.4.2.1.1): the coded
/// size in macroblocks minus the frame cropping. `payload` starts after the
/// NAL header. `None` when the SPS is truncated, malformed or uses syntax this
/// reader does not follow; the result is then unknown, not zero.
pub fn sps_resolution(payload: &[u8]) -> Option<Resolution> {
    let profile_idc = *payload.first()?;
    // constraint flags and level_idc are bytes 1 and 2.
    let mut r = BitReader::new(payload.get(3..)?);
    r.ue()?; // seq_parameter_set_id
    let mut chroma_format_idc = 1;
    let mut separate_colour_plane = false;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc > 3 {
            return None;
        }
        if chroma_format_idc == 3 {
            separate_colour_plane = r.bit()? == 1;
        }
        r.ue()?; // bit_depth_luma_minus8
        r.ue()?; // bit_depth_chroma_minus8
        r.bit()?; // qpprime_y_zero_transform_bypass_flag
        if r.bit()? == 1 {
            // seq_scaling_matrix_present_flag
            let lists = if chroma_format_idc == 3 { 12 } else { 8 };
            for i in 0..lists {
                if r.bit()? == 1 {
                    r.skip_scaling_list(if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    match r.ue()? {
        // pic_order_cnt_type
        0 => {
            r.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            r.bit()?; // delta_pic_order_always_zero_flag
            r.se()?; // offset_for_non_ref_pic
            r.se()?; // offset_for_top_to_bottom_field
            let cycle = r.ue()?;
            if cycle > 255 {
                return None;
            }
            for _ in 0..cycle {
                r.se()?;
            }
        }
        2 => {}
        _ => return None,
    }
    r.ue()?; // max_num_ref_frames
    r.bit()?; // gaps_in_frame_num_value_allowed_flag
    let width_mbs = u64::from(r.ue()?) + 1;
    let height_map_units = u64::from(r.ue()?) + 1;
    let frame_mbs_only = r.bit()? == 1;
    if !frame_mbs_only {
        r.bit()?; // mb_adaptive_frame_field_flag
    }
    r.bit()?; // direct_8x8_inference_flag
    let frame_height_mbs = height_map_units * if frame_mbs_only { 1 } else { 2 };
    let (mut width, mut height) = (width_mbs * 16, frame_height_mbs * 16);
    if r.bit()? == 1 {
        // frame_cropping_flag. ChromaArrayType 0 (monochrome or separate
        // planes) crops in luma samples, 4:2:0 in 2x2, 4:2:2 in 2x1.
        let (sub_w, sub_h) = match (chroma_format_idc, separate_colour_plane) {
            (0, _) | (3, true) => (1, 1),
            (1, _) => (2, 2),
            (2, _) => (2, 1),
            _ => (1, 1),
        };
        let unit_x = sub_w;
        let unit_y = sub_h * if frame_mbs_only { 1 } else { 2 };
        let (left, right) = (u64::from(r.ue()?), u64::from(r.ue()?));
        let (top, bottom) = (u64::from(r.ue()?), u64::from(r.ue()?));
        width = width.checked_sub(unit_x * (left + right))?;
        height = height.checked_sub(unit_y * (top + bottom))?;
    }
    let width = u32::try_from(width).ok().filter(|w| *w > 0)?;
    let height = u32::try_from(height).ok().filter(|h| *h > 0)?;
    Some(Resolution::new(width, height))
}

/// Reads unsigned Exp-Golomb values from the start of an RBSP, skipping
/// emulation prevention bytes. `None` when the data runs out.
struct BitReader<'a> {
    data: &'a [u8],
    byte: usize,
    bit: u8,
    zeros: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte: 0,
            bit: 0,
            zeros: 0,
        }
    }

    fn bit(&mut self) -> Option<u32> {
        if self.bit == 0 {
            // 00 00 03 -> the 03 is an emulation prevention byte.
            if self.zeros >= 2 && self.data.get(self.byte) == Some(&3) {
                self.byte += 1;
                self.zeros = 0;
            }
            let b = *self.data.get(self.byte)?;
            self.zeros = if b == 0 { self.zeros + 1 } else { 0 };
        }
        let b = self.data[self.byte];
        let v = (b >> (7 - self.bit)) & 1;
        self.bit += 1;
        if self.bit == 8 {
            self.bit = 0;
            self.byte += 1;
        }
        Some(u32::from(v))
    }

    /// Signed Exp-Golomb.
    fn se(&mut self) -> Option<i64> {
        let k = i64::from(self.ue()?);
        Some(if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) })
    }

    /// Skips a `scaling_list()` of `size` entries (7.3.2.1.1.1).
    fn skip_scaling_list(&mut self, size: usize) -> Option<()> {
        let (mut last, mut next) = (8i64, 8i64);
        for _ in 0..size {
            if next != 0 {
                next = (last + self.se()? + 256).rem_euclid(256);
            }
            if next != 0 {
                last = next;
            }
        }
        Some(())
    }

    fn ue(&mut self) -> Option<u32> {
        let mut leading = 0;
        while self.bit()? == 0 {
            leading += 1;
            if leading > 31 {
                return None;
            }
        }
        let mut v = 0u32;
        for _ in 0..leading {
            v = (v << 1) | self.bit()?;
        }
        Some((1u32 << leading) - 1 + v)
    }
}

/// Slice type of a slice NAL payload (after the one-byte NAL header):
/// `first_mb_in_slice` then `slice_type`, both Exp-Golomb. Values 5..=9 mean
/// "all slices of the picture have this type"; the result is folded to 0..=4
/// (0 P, 1 B, 2 I, 3 SP, 4 SI).
pub fn slice_type(payload: &[u8]) -> Option<u32> {
    let mut r = BitReader::new(payload);
    r.ue()?; // first_mb_in_slice
    r.ue().filter(|t| *t <= 9).map(|t| t % 5)
}

/// Repairs two defects of cros-codecs + Mesa VA-API H.264 output, in place.
///
/// 1. Mesa's encoder (radeonsi, 24.x and later) takes `nal_ref_idc` and
///    `nal_unit_type` from the application's packed slice header. cros-codecs
///    does not send one, so Mesa writes a zero slice NAL header byte: type 0,
///    which no valid stream contains. Every picture is a reference in our
///    low-delay streams. An I slice becomes an IDR slice (`0x65`) only when its
///    access unit carries an SPS, which cros-codecs writes in front of every IDR
///    and only there; every other slice, I or P, becomes a non-IDR reference
///    slice (`0x41`). The IDR slice header syntax itself comes from Mesa, which
///    knows from the picture parameters whether the picture is an IDR.
/// 2. The stream is encoded with VA's Constrained Baseline profile, but the
///    SPS carries `profile_idc` 66 with no constraint flags, which decoders
///    (cros-codecs among them) refuse as plain Baseline. `constraint_set0` and
///    `constraint_set1` are set, as Constrained Baseline requires. Setting bits
///    cannot create a start-code emulation.
///
/// Returns how many NAL units were changed.
pub fn repair_vaapi_stream(annex_b: &mut [u8]) -> usize {
    let starts_sequence = nal_unit_types(annex_b).contains(&NAL_SPS);
    let mut fixed = 0;
    let mut i = 0;
    while i + 4 <= annex_b.len() {
        if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            let h = i + 3;
            if annex_b[h] == 0 {
                annex_b[h] = match slice_type(&annex_b[h + 1..]) {
                    Some(2 | 4) if starts_sequence => 0x65,
                    _ => 0x41,
                };
                fixed += 1;
            } else if annex_b[h] & 0x1f == NAL_SPS
                && annex_b.get(h + 1) == Some(&66)
                && annex_b.get(h + 2).is_some_and(|c| c & 0xc0 != 0xc0)
            {
                annex_b[h + 2] |= 0xc0;
                fixed += 1;
            }
            i = h;
        } else {
            i += 1;
        }
    }
    fixed
}

/// H.264 level, as `level_idc` (10 times the level number).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Level(pub u8);

/// (level_idc, MaxMBPS, MaxFS) from H.264 Table A-1, levels 3.1 to 5.2.
const LEVELS: [(u8, u64, u64); 8] = [
    (31, 108_000, 3_600),
    (32, 216_000, 5_120),
    (40, 245_760, 8_192),
    (41, 245_760, 8_192),
    (42, 522_240, 8_704),
    (50, 589_824, 22_080),
    (51, 983_040, 36_864),
    (52, 2_073_600, 36_864),
];

/// Lowest level that allows `resolution` at `fps` frames per second.
/// Sizes beyond level 5.2 get 5.2 (the encoder may then refuse them).
pub fn level_for(resolution: Resolution, fps: u32) -> Level {
    let mbs = u64::from(resolution.width.div_ceil(16)) * u64::from(resolution.height.div_ceil(16));
    let mbps = mbs * u64::from(fps);
    LEVELS
        .iter()
        .find(|(_, max_mbps, max_fs)| mbs <= *max_fs && mbps <= *max_mbps)
        .map_or(Level(52), |(idc, _, _)| Level(*idc))
}

#[cfg(test)]
mod tests {
    #[test]
    fn nal_units_profiles_and_entropy_are_read() {
        // SPS: High (100), constraint flags 0, level 4.0; PPS ids 0 0 then
        // entropy 1 (ue(0) = 1, ue(0) = 1, flag 1: 0b111.....).
        let au = [
            0,
            0,
            0,
            1,
            0x67,
            100,
            0x00,
            40,
            0xff, //
            0,
            0,
            1,
            0x68,
            0b1110_0000, //
            0,
            0,
            1,
            0x65,
            0x88,
            0x84,
        ];
        let units = nal_units(&au);
        assert_eq!(
            units.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
            vec![NAL_SPS, NAL_PPS, NAL_IDR]
        );
        let sps = sps_profile(units[0].1).unwrap();
        assert_eq!(
            (sps.profile_idc, sps.level_idc, sps.name()),
            (100, 40, "High")
        );
        assert_eq!(pps_cabac(units[1].1), Some(true));
        // CAVLC: ue(0), ue(0), flag 0.
        assert_eq!(pps_cabac(&[0b1100_0000]), Some(false));
        assert_eq!(pps_cabac(&[]), None);
        let cb = SpsProfile {
            profile_idc: 66,
            constraint_flags: 0xc0,
            level_idc: 31,
        };
        assert_eq!(cb.name(), "Constrained Baseline");
        assert!(nal_units(&[1, 2, 3]).is_empty());
    }

    #[test]
    fn openh264_streams_read_as_constrained_baseline_with_cavlc() {
        use crate::codec::software::SoftwareEncoder;
        use crate::codec::{EncoderConfig, VideoEncoder};
        use crate::frame::YuvFrame;
        use crate::scale::{FrameRate, Preset, VideoProfile};
        let r = Resolution::new(320, 192);
        let config = EncoderConfig::new(r, VideoProfile::new(Preset::Native, FrameRate::Fps30));
        let mut enc = SoftwareEncoder::new(&config).unwrap();
        let au = enc
            .encode(&YuvFrame::black(r).unwrap(), 0)
            .unwrap()
            .unwrap();
        let units = nal_units(&au.data);
        let sps = units.iter().find(|(t, _)| *t == NAL_SPS).unwrap().1;
        let pps = units.iter().find(|(t, _)| *t == NAL_PPS).unwrap().1;
        assert_eq!(sps_profile(sps).unwrap().profile_idc, 66);
        assert_eq!(pps_cabac(pps), Some(false));
    }

    use super::*;

    #[test]
    fn finds_nal_types_with_both_start_codes() {
        let au = [
            0, 0, 0, 1, 0x67, 1, 2, // SPS, 4-byte start code
            0, 0, 1, 0x68, 3, // PPS, 3-byte start code
            0, 0, 1, 0x65, 9, 9, // IDR slice
        ];
        assert_eq!(nal_unit_types(&au), vec![NAL_SPS, NAL_PPS, NAL_IDR]);
        assert!(is_idr(&au));
        assert!(!is_idr(&[0, 0, 0, 1, 0x41, 7])); // non-IDR slice
        assert!(nal_unit_types(&[]).is_empty());
        assert!(nal_unit_types(&[0, 0, 1]).is_empty()); // start code, no header
        assert!(nal_unit_types(&[9, 9, 9, 9]).is_empty());
    }

    #[test]
    fn access_units_are_described_in_a_few_characters() {
        let idr = [
            0, 0, 0, 1, 0x09, 0xf0, // AUD (nal_ref_idc 0)
            0, 0, 0, 1, 0x67, 1, // SPS
            0, 0, 1, 0x68, 2, // PPS
            0, 0, 1, 0x65, 3, // IDR slice
            0, 0, 1, 0x65, 4, // IDR slice
        ];
        assert_eq!(describe_nal_units(&idr), "9n 7 8 5x2");
        let p = [0, 0, 1, 0x41, 5, 0, 0, 1, 0x01, 6, 0, 0, 1, 0x0c, 0xff];
        assert_eq!(describe_nal_units(&p), "1 1n 12n");
        assert_eq!(describe_nal_units(&[]), "");
        assert_eq!(nal_headers(&ACCESS_UNIT_DELIMITER), vec![0x09]);
    }

    #[test]
    fn exp_golomb_slice_types() {
        // first_mb 0 ('1'), slice_type 7 ('0001000') -> I; then padding.
        assert_eq!(slice_type(&[0b1000_1000, 0x80]), Some(2));
        // first_mb 0, slice_type 5 ('00110') -> P.
        assert_eq!(slice_type(&[0b1001_1000]), Some(0));
        // Real Mesa output: 88 81.. is an I slice, 9a.. a P slice.
        assert_eq!(slice_type(&[0x88, 0x81, 0x00, 0x17]), Some(2));
        assert_eq!(slice_type(&[0x9a, 0x00, 0x00, 0x7f]), Some(0));
        assert_eq!(slice_type(&[]), None);
        assert_eq!(slice_type(&[0, 0, 0, 0, 0]), None);
    }

    #[test]
    fn mesa_stream_defects_are_repaired() {
        // Bytes as Mesa radeonsi + cros-codecs produce them.
        let mut au = vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x20, 0, 0, 0, 1, 0x68, 0xce];
        au.extend([0, 0, 0, 1, 0x00, 0x88, 0x81, 0x00]); // broken IDR slice
        assert_eq!(repair_vaapi_stream(&mut au), 2);
        assert_eq!(nal_unit_types(&au), vec![NAL_SPS, NAL_PPS, NAL_IDR]);
        assert_eq!(&au[4..8], &[0x67, 0x42, 0xc0, 0x20]);
        // An I slice without parameter sets is not an IDR.
        let mut i_slice = vec![0, 0, 0, 1, 0x00, 0x88, 0x81, 0x00];
        assert_eq!(repair_vaapi_stream(&mut i_slice), 1);
        assert_eq!(nal_unit_types(&i_slice), vec![1]);
        let mut p = vec![0, 0, 0, 0, 1, 0x00, 0x9a, 0x00, 0x00, 0x7f];
        assert_eq!(repair_vaapi_stream(&mut p), 1);
        assert_eq!(p[5], 0x41);
        // Valid streams, and Main profile SPS, are left alone.
        let mut ok = vec![0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f, 0, 0, 1, 0x65, 0x88];
        let before = ok.clone();
        assert_eq!(repair_vaapi_stream(&mut ok), 0);
        assert_eq!(ok, before);
        let mut main = vec![0, 0, 0, 1, 0x67, 0x4d, 0x00, 0x28];
        assert_eq!(repair_vaapi_stream(&mut main), 0);
        assert_eq!(repair_vaapi_stream(&mut [0, 0, 1]), 0);
    }

    /// Writes SPS fields MSB first, for hand-made SPSs.
    #[derive(Default)]
    struct BitWriter {
        bytes: Vec<u8>,
        len: usize,
    }

    impl BitWriter {
        fn bit(&mut self, b: u32) -> &mut Self {
            if self.len.is_multiple_of(8) {
                self.bytes.push(0);
            }
            if b != 0 {
                *self.bytes.last_mut().unwrap() |= 0x80 >> (self.len % 8);
            }
            self.len += 1;
            self
        }

        fn ue(&mut self, v: u32) -> &mut Self {
            let code = u64::from(v) + 1;
            let bits = 64 - code.leading_zeros();
            for _ in 1..bits {
                self.bit(0);
            }
            for i in (0..bits).rev() {
                self.bit(((code >> i) & 1) as u32);
            }
            self
        }

        fn se(&mut self, v: i32) -> &mut Self {
            let k = if v > 0 { 2 * v - 1 } else { -2 * v };
            self.ue(k as u32)
        }

        /// The SPS payload: profile, constraint byte, level, then the bits
        /// with a stop bit.
        fn sps(&mut self, profile_idc: u8) -> Vec<u8> {
            self.bit(1);
            let mut out = vec![profile_idc, 0, 40];
            out.extend(&self.bytes);
            out
        }
    }

    fn openh264_sps(size: Resolution) -> Vec<u8> {
        use crate::codec::software::SoftwareEncoder;
        use crate::codec::{EncoderConfig, VideoEncoder};
        use crate::frame::YuvFrame;
        use crate::scale::{FrameRate, Preset, VideoProfile};
        let config = EncoderConfig::new(size, VideoProfile::new(Preset::P720, FrameRate::Fps30));
        let mut enc = SoftwareEncoder::new(&config).unwrap();
        let au = enc
            .encode(&YuvFrame::black(size).unwrap(), 0)
            .unwrap()
            .unwrap();
        let sps = sps_payloads(&au.data);
        assert_eq!(sps.len(), 1, "{size}: one SPS in the first access unit");
        sps[0].to_vec()
    }

    #[test]
    fn sps_resolution_reads_real_encoder_output() {
        // Sizes that are and are not multiples of 16, so cropping is covered.
        for (w, h) in [
            (16, 16),
            (200, 100),
            (318, 190),
            (320, 192),
            (640, 368),
            (1280, 720),
            (1920, 1080),
            (2560, 1440),
        ] {
            let size = Resolution::new(w, h);
            assert_eq!(sps_resolution(&openh264_sps(size)), Some(size), "{size}");
        }
    }

    #[test]
    fn sps_resolution_follows_high_profile_and_field_syntax() {
        // High profile, 4:2:0, a scaling matrix with one 4x4 and one 8x8 list,
        // POC type 1, interlaced, cropped: 1920x1080 as broadcast sends it.
        let mut w = BitWriter::default();
        w.ue(0) // seq_parameter_set_id
            .ue(1) // chroma_format_idc 4:2:0
            .ue(0)
            .ue(0) // bit depths
            .bit(0) // qpprime_y_zero_transform_bypass_flag
            .bit(1); // seq_scaling_matrix_present_flag
        for list in 0..8 {
            w.bit(u32::from(list == 0 || list == 6));
            if list == 0 {
                for _ in 0..16 {
                    w.se(1);
                }
            }
            if list == 6 {
                w.se(-8); // next scale 0: the rest of the list is implied
            }
        }
        w.ue(0) // log2_max_frame_num_minus4
            .ue(1) // pic_order_cnt_type 1
            .bit(0)
            .se(-2)
            .se(3)
            .ue(2)
            .se(1)
            .se(-1) // two offsets in the cycle
            .ue(4) // max_num_ref_frames
            .bit(0) // gaps
            .ue(119) // 120 macroblocks wide
            .ue(33) // 34 map units = 68 macroblock rows (fields)
            .bit(0) // frame_mbs_only_flag 0
            .bit(1) // mb_adaptive_frame_field_flag
            .bit(1) // direct_8x8_inference_flag
            .bit(1) // frame_cropping_flag
            .ue(0)
            .ue(0)
            .ue(0)
            .ue(2); // bottom: 2 * CropUnitY (4) = 8 lines
        assert_eq!(
            sps_resolution(&w.sps(100)),
            Some(Resolution::new(1920, 1080))
        );

        // Baseline, POC type 2, a 4:2:0 crop on every side.
        let mut w = BitWriter::default();
        w.ue(0)
            .ue(0)
            .ue(2)
            .ue(1)
            .bit(0)
            .ue(19) // 320
            .ue(11) // 192
            .bit(1)
            .bit(1)
            .bit(1)
            .ue(1)
            .ue(2)
            .ue(3)
            .ue(4); // 320 - 2*3, 192 - 2*7
        assert_eq!(sps_resolution(&w.sps(66)), Some(Resolution::new(314, 178)));
    }

    #[test]
    fn unreadable_sps_is_unknown_not_a_size() {
        let good = openh264_sps(Resolution::new(640, 368));
        assert_eq!(sps_resolution(&[]), None);
        assert_eq!(sps_resolution(&good[..4]), None, "truncated");
        // Cropping larger than the picture.
        let mut w = BitWriter::default();
        w.ue(0).ue(0).ue(2).ue(1).bit(0).ue(0).ue(0).bit(1).bit(1);
        w.bit(1).ue(0).ue(9).ue(0).ue(0); // 16 - 2*9 < 0
        assert_eq!(sps_resolution(&w.sps(66)), None);
        // pic_order_cnt_type 3 does not exist.
        let mut w = BitWriter::default();
        w.ue(0).ue(0).ue(3);
        assert_eq!(sps_resolution(&w.sps(66)), None);
        // Without SPS there is nothing to read.
        assert!(sps_payloads(&[0, 0, 0, 1, 0x65, 0x88]).is_empty());
        // The payload runs from after the SPS header to the next start code.
        let mut au = vec![0, 0, 0, 1, 0x67];
        au.extend(&good);
        au.extend([0, 0, 0, 1, 0x68, 0xce]);
        assert_eq!(sps_payloads(&au)[0][..good.len()], good[..]);
    }

    #[test]
    fn levels_for_the_presets() {
        let r = Resolution::new;
        assert_eq!(level_for(r(1280, 720), 30), Level(31));
        assert_eq!(level_for(r(1280, 720), 60), Level(32));
        assert_eq!(level_for(r(1920, 1080), 30), Level(40));
        assert_eq!(level_for(r(1920, 1080), 60), Level(42));
        assert_eq!(level_for(r(2560, 1440), 30), Level(50));
        assert_eq!(level_for(r(2560, 1440), 60), Level(51));
        assert_eq!(level_for(r(2304, 1440), 60), Level(51));
        assert_eq!(level_for(r(7680, 4320), 60), Level(52));
    }
}
