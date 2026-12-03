//! A fuller reading of H.264 parameter sets and slice headers (H.264 7.3),
//! for diagnosing encoders whose streams a decoder refuses. Pure, no I/O.
//!
//! Every reader returns what it could read: a field the stream does not
//! carry, or that comes after syntax this reader does not follow, is `None`.

use super::{BitReader, SpsProfile};

fn bits(r: &mut BitReader<'_>, n: u32) -> Option<u32> {
    let mut v = 0;
    for _ in 0..n {
        v = (v << 1) | r.bit()?;
    }
    Some(v)
}

/// One NAL unit of an Annex B buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nal<'a> {
    /// `nal_ref_idc`, 0 to 3.
    pub ref_idc: u8,
    /// `nal_unit_type`.
    pub kind: u8,
    /// The bytes after the one-byte header, up to the next start code.
    pub payload: &'a [u8],
}

/// Every NAL unit in an Annex B buffer, in order.
pub fn nals(annex_b: &[u8]) -> Vec<Nal<'_>> {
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
            let mut end = starts.get(n + 1).map_or(annex_b.len(), |next| next - 3);
            // The zero byte of a following 4-byte start code.
            while end > h + 1 && annex_b[end - 1] == 0 {
                end -= 1;
            }
            Some(Nal {
                ref_idc: (header >> 5) & 3,
                kind: header & 0x1f,
                payload: &annex_b[h + 1..end.max(h + 1)],
            })
        })
        .collect()
}

/// Name of a NAL unit type.
pub fn nal_name(kind: u8) -> &'static str {
    match kind {
        1 => "slice",
        2..=4 => "partition",
        5 => "IDR slice",
        6 => "SEI",
        7 => "SPS",
        8 => "PPS",
        9 => "AUD",
        10 => "end of sequence",
        11 => "end of stream",
        12 => "filler",
        13 => "SPS extension",
        14 => "prefix",
        15 => "subset SPS",
        19 => "auxiliary slice",
        20 => "extension slice",
        _ => "other",
    }
}

/// The VUI fields that matter to a low-latency decoder (Annex E).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Vui {
    /// `num_units_in_tick`, `time_scale`, `fixed_frame_rate_flag`.
    pub timing: Option<(u32, u32, bool)>,
    pub nal_hrd: bool,
    pub vcl_hrd: bool,
    pub pic_struct_present: bool,
    /// `max_num_reorder_frames` and `max_dec_frame_buffering`, when the
    /// stream carries `bitstream_restriction`. Without them a decoder must
    /// assume frames can come out of order and may hold pictures back.
    pub reorder: Option<(u32, u32)>,
}

/// A sequence parameter set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sps {
    pub profile: SpsProfile,
    pub id: u32,
    pub chroma_format_idc: u32,
    pub log2_max_frame_num: u32,
    pub poc_type: u32,
    /// For `poc_type` 0.
    pub log2_max_poc_lsb: Option<u32>,
    /// For `poc_type` 1.
    pub delta_pic_order_always_zero: bool,
    pub max_num_ref_frames: u32,
    pub gaps_in_frame_num_allowed: bool,
    pub width_mbs: u32,
    pub height_map_units: u32,
    pub frame_mbs_only: bool,
    pub direct_8x8_inference: bool,
    /// Left, right, top, bottom, in crop units.
    pub crop: Option<(u32, u32, u32, u32)>,
    /// `None` when absent; `Some` with what could be read when present.
    pub vui: Option<Vui>,
    /// Whether the VUI was read to its end.
    pub vui_complete: bool,
}

fn skip_hrd(r: &mut BitReader<'_>) -> Option<()> {
    let count = r.ue()? + 1;
    if count > 32 {
        return None;
    }
    bits(r, 8)?; // bit_rate_scale, cpb_size_scale
    for _ in 0..count {
        r.ue()?;
        r.ue()?;
        r.bit()?;
    }
    bits(r, 20)?; // four 5-bit lengths
    Some(())
}

fn read_vui(r: &mut BitReader<'_>, vui: &mut Vui) -> Option<()> {
    if r.bit()? == 1 {
        // aspect_ratio_info_present_flag
        if bits(r, 8)? == 255 {
            bits(r, 32)?; // sar_width, sar_height
        }
    }
    if r.bit()? == 1 {
        r.bit()?; // overscan_appropriate_flag
    }
    if r.bit()? == 1 {
        // video_signal_type_present_flag
        bits(r, 4)?;
        if r.bit()? == 1 {
            bits(r, 24)?;
        }
    }
    if r.bit()? == 1 {
        // chroma_loc_info_present_flag
        r.ue()?;
        r.ue()?;
    }
    if r.bit()? == 1 {
        let units = bits(r, 32)?;
        let scale = bits(r, 32)?;
        vui.timing = Some((units, scale, r.bit()? == 1));
    }
    vui.nal_hrd = r.bit()? == 1;
    if vui.nal_hrd {
        skip_hrd(r)?;
    }
    vui.vcl_hrd = r.bit()? == 1;
    if vui.vcl_hrd {
        skip_hrd(r)?;
    }
    if vui.nal_hrd || vui.vcl_hrd {
        r.bit()?; // low_delay_hrd_flag
    }
    vui.pic_struct_present = r.bit()? == 1;
    if r.bit()? == 1 {
        // bitstream_restriction_flag
        r.bit()?; // motion_vectors_over_pic_boundaries_flag
        r.ue()?; // max_bytes_per_pic_denom
        r.ue()?; // max_bits_per_mb_denom
        r.ue()?; // log2_max_mv_length_horizontal
        r.ue()?; // log2_max_mv_length_vertical
        let reorder = r.ue()?;
        let buffering = r.ue()?;
        vui.reorder = Some((reorder, buffering));
    }
    Some(())
}

/// Reads an SPS. `payload` starts after the NAL header.
pub fn parse_sps(payload: &[u8]) -> Option<Sps> {
    let profile = super::sps_profile(payload)?;
    let mut r = BitReader::new(payload.get(3..)?);
    let id = r.ue()?;
    let mut chroma_format_idc = 1;
    if matches!(
        profile.profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            r.bit()?;
        }
        r.ue()?;
        r.ue()?;
        r.bit()?;
        if r.bit()? == 1 {
            let lists = if chroma_format_idc == 3 { 12 } else { 8 };
            for i in 0..lists {
                if r.bit()? == 1 {
                    r.skip_scaling_list(if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    let log2_max_frame_num = r.ue()? + 4;
    let poc_type = r.ue()?;
    let mut log2_max_poc_lsb = None;
    let mut delta_pic_order_always_zero = false;
    match poc_type {
        0 => log2_max_poc_lsb = Some(r.ue()? + 4),
        1 => {
            delta_pic_order_always_zero = r.bit()? == 1;
            r.se()?;
            r.se()?;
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
    let max_num_ref_frames = r.ue()?;
    let gaps_in_frame_num_allowed = r.bit()? == 1;
    let width_mbs = r.ue()? + 1;
    let height_map_units = r.ue()? + 1;
    let frame_mbs_only = r.bit()? == 1;
    if !frame_mbs_only {
        r.bit()?;
    }
    let direct_8x8_inference = r.bit()? == 1;
    let crop = if r.bit()? == 1 {
        Some((r.ue()?, r.ue()?, r.ue()?, r.ue()?))
    } else {
        None
    };
    let mut sps = Sps {
        profile,
        id,
        chroma_format_idc,
        log2_max_frame_num,
        poc_type,
        log2_max_poc_lsb,
        delta_pic_order_always_zero,
        max_num_ref_frames,
        gaps_in_frame_num_allowed,
        width_mbs,
        height_map_units,
        frame_mbs_only,
        direct_8x8_inference,
        crop,
        vui: None,
        vui_complete: false,
    };
    // vui_parameters_present_flag; a stream that ends here has no VUI.
    if r.bit() == Some(1) {
        let mut vui = Vui::default();
        sps.vui_complete = read_vui(&mut r, &mut vui).is_some();
        sps.vui = Some(vui);
    }
    Some(sps)
}

impl Sps {
    /// One line with every field, for a log.
    pub fn describe(&self) -> String {
        let mut s = format!(
            "SPS id {}: {} level {}.{} (constraint flags 0x{:02X}), {}x{} MBs{}, frame_num {} bits, POC type {}",
            self.id,
            self.profile.name(),
            self.profile.level_idc / 10,
            self.profile.level_idc % 10,
            self.profile.constraint_flags,
            self.width_mbs,
            self.height_map_units,
            if self.frame_mbs_only { "" } else { " (fields)" },
            self.log2_max_frame_num,
            self.poc_type
        );
        if let Some(b) = self.log2_max_poc_lsb {
            s += &format!(" (POC lsb {b} bits)");
        }
        s += &format!(
            ", max ref frames {}, gaps in frame_num {}, direct 8x8 {}, crop {}",
            self.max_num_ref_frames,
            self.gaps_in_frame_num_allowed,
            self.direct_8x8_inference,
            self.crop
                .map_or("none".into(), |(l, r, t, b)| format!("l{l} r{r} t{t} b{b}"))
        );
        match &self.vui {
            None => s += ", no VUI",
            Some(v) => {
                s += &format!(
                    ", VUI: timing {}, NAL HRD {}, VCL HRD {}, pic_struct {}, reorder {}{}",
                    v.timing.map_or("none".into(), |(u, t, f)| format!(
                        "{u}/{t}{}",
                        if f { " fixed" } else { "" }
                    )),
                    v.nal_hrd,
                    v.vcl_hrd,
                    v.pic_struct_present,
                    v.reorder.map_or(
                        "not stated (decoder may hold frames)".into(),
                        |(n, d)| format!("max_num_reorder_frames {n}, max_dec_frame_buffering {d}")
                    ),
                    if self.vui_complete {
                        ""
                    } else {
                        " (VUI not fully read)"
                    }
                );
            }
        }
        s
    }
}

/// A picture parameter set, up to the fields every profile has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pps {
    pub id: u32,
    pub sps_id: u32,
    pub cabac: bool,
    pub bottom_field_pic_order_present: bool,
    pub slice_groups: u32,
    pub num_ref_idx_l0_default: u32,
    pub num_ref_idx_l1_default: u32,
    pub weighted_pred: bool,
    pub weighted_bipred_idc: u32,
    pub pic_init_qp: i64,
    pub chroma_qp_index_offset: i64,
    pub deblocking_filter_control_present: bool,
    pub constrained_intra_pred: bool,
    pub redundant_pic_cnt_present: bool,
}

/// Reads a PPS. `None` for slice groups (FMO), which this reader skips.
pub fn parse_pps(payload: &[u8]) -> Option<Pps> {
    let mut r = BitReader::new(payload);
    let id = r.ue()?;
    let sps_id = r.ue()?;
    let cabac = r.bit()? == 1;
    let bottom_field_pic_order_present = r.bit()? == 1;
    let slice_groups = r.ue()? + 1;
    if slice_groups > 1 {
        return None;
    }
    let num_ref_idx_l0_default = r.ue()? + 1;
    let num_ref_idx_l1_default = r.ue()? + 1;
    let weighted_pred = r.bit()? == 1;
    let weighted_bipred_idc = bits(&mut r, 2)?;
    let pic_init_qp = 26 + r.se()?;
    r.se()?; // pic_init_qs
    let chroma_qp_index_offset = r.se()?;
    Some(Pps {
        id,
        sps_id,
        cabac,
        bottom_field_pic_order_present,
        slice_groups,
        num_ref_idx_l0_default,
        num_ref_idx_l1_default,
        weighted_pred,
        weighted_bipred_idc,
        pic_init_qp,
        chroma_qp_index_offset,
        deblocking_filter_control_present: r.bit()? == 1,
        constrained_intra_pred: r.bit()? == 1,
        redundant_pic_cnt_present: r.bit()? == 1,
    })
}

impl Pps {
    pub fn describe(&self) -> String {
        format!(
            "PPS id {} (SPS {}): {}, ref idx defaults L0 {} L1 {}, weighted pred {} bipred {}, init QP {}, chroma QP offset {}, deblocking control {}, constrained intra {}, redundant pic cnt {}, bottom field POC {}",
            self.id,
            self.sps_id,
            if self.cabac { "CABAC" } else { "CAVLC" },
            self.num_ref_idx_l0_default,
            self.num_ref_idx_l1_default,
            self.weighted_pred,
            self.weighted_bipred_idc,
            self.pic_init_qp,
            self.chroma_qp_index_offset,
            self.deblocking_filter_control_present,
            self.constrained_intra_pred,
            self.redundant_pic_cnt_present,
            self.bottom_field_pic_order_present
        )
    }
}

/// A slice header, as far as it could be read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SliceHeader {
    pub first_mb: u32,
    /// 0 P, 1 B, 2 I, 3 SP, 4 SI (folded from 5..=9).
    pub slice_type: u32,
    pub pps_id: u32,
    pub frame_num: Option<u32>,
    pub field: bool,
    pub idr_pic_id: Option<u32>,
    pub poc_lsb: Option<u32>,
    pub num_ref_idx_override: Option<(u32, Option<u32>)>,
    /// `modification_of_pic_nums_idc` values of list 0, when modified.
    pub ref_list_modification: Vec<u32>,
    /// Long-term reference marking of an IDR.
    pub long_term_reference: Option<bool>,
    /// `memory_management_control_operation` values (adaptive marking).
    pub mmco: Vec<u32>,
    pub cabac_init_idc: Option<u32>,
    pub qp: Option<i64>,
    pub disable_deblocking: Option<u32>,
    /// Where reading stopped early, and why.
    pub stopped: Option<&'static str>,
}

/// Reads a slice header, given the parameter sets it refers to (the caller
/// picks them by id; one of each is the common case).
pub fn parse_slice_header(nal: &Nal<'_>, sps: &Sps, pps: &Pps) -> Option<SliceHeader> {
    let mut r = BitReader::new(nal.payload);
    let mut h = SliceHeader {
        first_mb: r.ue()?,
        ..Default::default()
    };
    let raw = r.ue()?;
    if raw > 9 {
        return None;
    }
    h.slice_type = raw % 5;
    h.pps_id = r.ue()?;
    let stop = |mut h: SliceHeader, why| {
        h.stopped = Some(why);
        Some(h)
    };
    h.frame_num = Some(bits(&mut r, sps.log2_max_frame_num)?);
    if !sps.frame_mbs_only {
        h.field = r.bit()? == 1;
        if h.field {
            r.bit()?;
        }
    }
    if nal.kind == 5 {
        h.idr_pic_id = Some(r.ue()?);
    }
    match sps.poc_type {
        0 => {
            h.poc_lsb = Some(bits(&mut r, sps.log2_max_poc_lsb?)?);
            if pps.bottom_field_pic_order_present && !h.field {
                r.se()?;
            }
        }
        1 if !sps.delta_pic_order_always_zero => {
            r.se()?;
            if pps.bottom_field_pic_order_present && !h.field {
                r.se()?;
            }
        }
        _ => {}
    }
    if pps.redundant_pic_cnt_present {
        r.ue()?;
    }
    let (p, b) = (matches!(h.slice_type, 0 | 3), h.slice_type == 1);
    if b {
        r.bit()?; // direct_spatial_mv_pred_flag
    }
    if p || b {
        if r.bit()? == 1 {
            let l0 = r.ue()? + 1;
            let l1 = if b { Some(r.ue()? + 1) } else { None };
            h.num_ref_idx_override = Some((l0, l1));
        }
        // ref_pic_list_modification
        for list in 0..if b { 2 } else { 1 } {
            if r.bit()? == 1 {
                loop {
                    let idc = r.ue()?;
                    if idc == 3 {
                        break;
                    }
                    if idc > 5 {
                        return stop(h, "bad ref list modification");
                    }
                    r.ue()?;
                    if list == 0 {
                        h.ref_list_modification.push(idc);
                    }
                }
            }
        }
    }
    if (pps.weighted_pred && p) || (pps.weighted_bipred_idc == 1 && b) {
        return stop(h, "weighted prediction table not read");
    }
    if nal.ref_idc != 0 {
        if nal.kind == 5 {
            r.bit()?; // no_output_of_prior_pics_flag
            h.long_term_reference = Some(r.bit()? == 1);
        } else if r.bit()? == 1 {
            loop {
                let op = r.ue()?;
                if op == 0 {
                    break;
                }
                if op > 6 {
                    return stop(h, "bad memory management operation");
                }
                h.mmco.push(op);
                if matches!(op, 1 | 3) {
                    r.ue()?;
                }
                if matches!(op, 2 | 3 | 6) {
                    r.ue()?;
                }
                if op == 4 {
                    r.ue()?;
                }
            }
        }
    }
    if pps.cabac && h.slice_type != 2 && h.slice_type != 4 {
        h.cabac_init_idc = Some(r.ue()?);
    }
    h.qp = Some(pps.pic_init_qp + r.se()?);
    if h.slice_type == 3 || h.slice_type == 4 {
        return stop(h, "SP/SI slice");
    }
    if pps.deblocking_filter_control_present {
        let idc = r.ue()?;
        if idc != 1 {
            r.se()?;
            r.se()?;
        }
        h.disable_deblocking = Some(idc);
    }
    Some(h)
}

impl SliceHeader {
    pub fn describe(&self) -> String {
        let kind = ["P", "B", "I", "SP", "SI"][self.slice_type as usize];
        let mut s = format!("{kind} first_mb {}", self.first_mb);
        if let Some(f) = self.frame_num {
            s += &format!(" frame_num {f}");
        }
        if let Some(id) = self.idr_pic_id {
            s += &format!(" idr_pic_id {id}");
        }
        if let Some(p) = self.poc_lsb {
            s += &format!(" poc_lsb {p}");
        }
        if let Some((l0, l1)) = self.num_ref_idx_override {
            s += &format!(" refs L0 {l0}");
            if let Some(l1) = l1 {
                s += &format!(" L1 {l1}");
            }
        }
        if !self.ref_list_modification.is_empty() {
            s += &format!(" list mod {:?}", self.ref_list_modification);
        }
        if self.long_term_reference == Some(true) {
            s += " long-term IDR";
        }
        if !self.mmco.is_empty() {
            s += &format!(" MMCO {:?}", self.mmco);
        }
        if let Some(q) = self.qp {
            s += &format!(" QP {q}");
        }
        if let Some(d) = self.disable_deblocking {
            s += &format!(" deblock idc {d}");
        }
        if let Some(why) = self.stopped {
            s += &format!(" ({why})");
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::software::SoftwareEncoder;
    use crate::codec::{EncoderConfig, H264Profile, VideoEncoder};
    use crate::scale::{FrameRate, Resolution};
    use crate::YuvFrame;

    #[test]
    fn openh264_stream_reads_fully() {
        let r = Resolution::new(320, 192);
        let config = EncoderConfig {
            resolution: r,
            frame_rate: FrameRate::Fps30,
            bitrate_bps: 1_000_000,
            keyframe_interval: std::time::Duration::from_secs(1),
            profile: H264Profile::ConstrainedBaseline,
        };
        let mut enc = SoftwareEncoder::new(&config).unwrap();
        let mut frames = Vec::new();
        for i in 0..6u32 {
            let mut f = YuvFrame::black(r).unwrap();
            f.planes_mut().0.iter_mut().enumerate().for_each(|(n, p)| {
                *p = ((n as u32 / 7 + i) % 200) as u8 + 16;
            });
            frames.push(enc.encode(&f, u64::from(i) * 33_333).unwrap().unwrap().data);
        }
        let first = nals(&frames[0]);
        let sps = first.iter().find(|n| n.kind == 7).unwrap();
        let pps = first.iter().find(|n| n.kind == 8).unwrap();
        let sps = parse_sps(sps.payload).unwrap();
        let pps = parse_pps(pps.payload).unwrap();
        assert_eq!((sps.width_mbs, sps.height_map_units), (20, 12));
        assert!(sps.frame_mbs_only);
        assert!(!pps.cabac);
        assert!(sps.describe().contains("Constrained Baseline"));
        let idr = first.iter().find(|n| n.kind == 5).unwrap();
        let h = parse_slice_header(idr, &sps, &pps).unwrap();
        assert_eq!((h.first_mb, h.slice_type, h.frame_num), (0, 2, Some(0)));
        assert!(h.idr_pic_id.is_some() && h.qp.is_some() && h.stopped.is_none());
        let later: Vec<Nal<'_>> = frames[1..].iter().flat_map(|f| nals(f)).collect();
        let slice = later.iter().find(|n| n.kind == 1).expect("a P slice");
        let h = parse_slice_header(slice, &sps, &pps).unwrap();
        assert_eq!(h.slice_type, 0);
        assert!(h.frame_num.is_some_and(|f| f >= 1) && h.stopped.is_none());
        assert!(h.describe().starts_with("P first_mb 0 frame_num "));
    }

    #[test]
    fn nals_carry_ref_idc_and_trim_start_code_zeros() {
        let data = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x41, 9, 0, 0, 1, 0x06, 5,
        ];
        let n = nals(&data);
        assert_eq!(n.len(), 3);
        assert_eq!(
            (n[0].ref_idc, n[0].kind, n[0].payload),
            (3, 7, &[1u8, 2][..])
        );
        assert_eq!((n[1].ref_idc, n[1].kind, n[1].payload), (2, 1, &[9u8][..]));
        assert_eq!((n[2].ref_idc, n[2].kind), (0, 6));
        assert_eq!(nal_name(9), "AUD");
    }
}
