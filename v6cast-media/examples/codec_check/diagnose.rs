//! Details of a stream a decoder refused: its parameter sets, reference
//! handling and the NAL units of the first and the failing frames, so the
//! log alone shows what the encoder does differently.

use std::collections::{BTreeMap, HashMap};

use v6cast_media::codec::h264::syntax::{
    nal_name, nals, parse_pps, parse_slice_header, parse_sps, Pps, SliceHeader, Sps,
};

/// openh264's `DECODING_STATE` bits, from the error text of the openh264
/// crate ("... Native:<n>. ...").
pub fn openh264_state(text: &str) -> String {
    let Some(n) = text
        .split("Native:")
        .nth(1)
        .and_then(|t| t.split('.').next())
        .and_then(|t| t.trim().parse::<i64>().ok())
    else {
        return text.to_string();
    };
    const NAMES: [(i64, &str); 12] = [
        (0x1, "frame pending"),
        (0x2, "reference lost"),
        (0x4, "bitstream error"),
        (0x8, "dependency layer lost"),
        (0x10, "no parameter sets"),
        (0x20, "data error concealed"),
        (0x40, "reference list null"),
        (0x1000, "invalid argument"),
        (0x2000, "initial option expected"),
        (0x4000, "out of memory"),
        (0x8000, "destination buffer too small"),
        (0x10000, "unknown"),
    ];
    let names: Vec<&str> = NAMES
        .iter()
        .filter(|(bit, _)| n & bit != 0)
        .map(|(_, name)| *name)
        .collect();
    format!("state 0x{n:X} ({})", names.join(", "))
}

/// One access unit for the report.
pub struct Frame<'a> {
    pub index: u32,
    pub keyframe: bool,
    pub data: &'a [u8],
    /// The decoder gave a picture for it.
    pub decoded: bool,
    /// What the decoder made of it, for the log ("picture", "no picture", or
    /// the error), with the decoder's name in front if it helps.
    pub outcome: String,
}

struct Params {
    sps: HashMap<u32, Sps>,
    pps: HashMap<u32, Pps>,
}

impl Params {
    fn slice(
        &self,
        nal: &v6cast_media::codec::h264::syntax::Nal<'_>,
    ) -> Result<SliceHeader, &'static str> {
        // pps_id is the third Exp-Golomb field; read with any PPS first.
        let pps = self.pps.values().next().ok_or("no PPS yet")?;
        let sps = self.sps.get(&pps.sps_id).ok_or("no SPS yet")?;
        let probe = parse_slice_header(nal, sps, pps).ok_or("unreadable slice header")?;
        match self.pps.get(&probe.pps_id) {
            Some(p) if p.id != pps.id => {
                let s = self.sps.get(&p.sps_id).ok_or("no SPS for its PPS")?;
                parse_slice_header(nal, s, p).ok_or("unreadable slice header")
            }
            _ => Ok(probe),
        }
    }
}

/// Log lines describing `frames`.
pub fn report(frames: &[Frame<'_>]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut params = Params {
        sps: HashMap::new(),
        pps: HashMap::new(),
    };
    let mut kinds: BTreeMap<u8, u32> = BTreeMap::new();
    let mut seen_sets: Vec<String> = Vec::new();
    let (mut min_slices, mut max_slices) = (u32::MAX, 0u32);
    let (mut long_term, mut list_mods, mut overrides) = (0u32, 0u32, 0u32);
    let mut mmco: BTreeMap<u32, u32> = BTreeMap::new();
    let mut non_ref_frames = 0u32;
    let mut frame_num_jumps: Vec<String> = Vec::new();
    let mut prev: Option<(u32, bool)> = None; // frame_num, was reference
    let mut pocs: Vec<String> = Vec::new();
    let mut qps: Vec<i64> = Vec::new();
    let mut unreadable = 0u32;
    let mut detail: Vec<String> = Vec::new();
    let failing: Vec<usize> = frames
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.decoded)
        .map(|(n, _)| n)
        .take(6)
        .collect();

    for (n, f) in frames.iter().enumerate() {
        let units = nals(f.data);
        let mut slices = 0u32;
        let mut parts: Vec<String> = Vec::new();
        let mut first_slice: Option<(SliceHeader, u8)> = None;
        for u in &units {
            *kinds.entry(u.kind).or_default() += 1;
            match u.kind {
                7 => {
                    if let Some(s) = parse_sps(u.payload) {
                        let text = s.describe();
                        if !seen_sets.contains(&text) {
                            seen_sets.push(text);
                        }
                        params.sps.insert(s.id, s);
                    }
                    parts.push(format!("SPS {} B", u.payload.len() + 1));
                }
                8 => {
                    if let Some(p) = parse_pps(u.payload) {
                        let text = p.describe();
                        if !seen_sets.contains(&text) {
                            seen_sets.push(text);
                        }
                        params.pps.insert(p.id, p);
                    }
                    parts.push(format!("PPS {} B", u.payload.len() + 1));
                }
                1 | 5 => {
                    slices += 1;
                    match params.slice(u) {
                        Ok(h) => {
                            if h.long_term_reference == Some(true) {
                                long_term += 1;
                            }
                            if !h.ref_list_modification.is_empty() {
                                list_mods += 1;
                            }
                            if h.num_ref_idx_override.is_some() {
                                overrides += 1;
                            }
                            for op in &h.mmco {
                                *mmco.entry(*op).or_default() += 1;
                            }
                            if slices <= 3 {
                                parts.push(format!(
                                    "{} ref {} {} B [{}]",
                                    nal_name(u.kind),
                                    u.ref_idc,
                                    u.payload.len() + 1,
                                    h.describe()
                                ));
                            }
                            if first_slice.is_none() {
                                first_slice = Some((h, u.ref_idc));
                            }
                        }
                        Err(why) => {
                            unreadable += 1;
                            if slices <= 3 {
                                parts.push(format!(
                                    "{} ref {} {} B [{why}]",
                                    nal_name(u.kind),
                                    u.ref_idc,
                                    u.payload.len() + 1
                                ));
                            }
                        }
                    }
                }
                _ => parts.push(format!("{} {} B", nal_name(u.kind), u.payload.len() + 1)),
            }
        }
        if slices > 3 {
            parts.push(format!("... {} more slices", slices - 3));
        }
        min_slices = min_slices.min(slices);
        max_slices = max_slices.max(slices);
        if let Some((h, ref_idc)) = &first_slice {
            if *ref_idc == 0 {
                non_ref_frames += 1;
            }
            if let Some(q) = h.qp {
                qps.push(q);
            }
            if pocs.len() < 12 {
                pocs.push(h.poc_lsb.map_or("-".into(), |p| p.to_string()));
            }
            if let Some(fnum) = h.frame_num {
                let expected = match (h.idr_pic_id.is_some(), prev) {
                    (true, _) | (_, None) => None,
                    (false, Some((p, true))) => Some(p + 1),
                    (false, Some((p, false))) => Some(p),
                };
                let max = params
                    .pps
                    .get(&h.pps_id)
                    .and_then(|p| params.sps.get(&p.sps_id))
                    .map_or(u32::MAX, |s| 1u32 << s.log2_max_frame_num.min(31));
                if let Some(e) = expected {
                    if fnum != e % max && frame_num_jumps.len() < 5 {
                        frame_num_jumps.push(format!(
                            "frame {}: frame_num {fnum}, expected {}",
                            f.index,
                            e % max
                        ));
                    }
                }
                prev = Some((fnum, *ref_idc != 0));
            }
        }
        if n < 6 || failing.contains(&n) {
            detail.push(format!(
                "    frame {} ({}{} B): {} | {}",
                f.index,
                if f.keyframe { "keyframe, " } else { "" },
                f.data.len(),
                f.outcome,
                parts.join(" | ")
            ));
        }
    }

    lines.push(format!(
        "  stream details ({} access units): NAL units {}",
        frames.len(),
        kinds
            .iter()
            .map(|(k, n)| format!("{} x{n}", nal_name(*k)))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    for s in &seen_sets {
        lines.push(format!("  {s}"));
    }
    let fmt_qp = if qps.is_empty() {
        "-".to_string()
    } else {
        format!(
            "{}..{}",
            qps.iter().min().unwrap(),
            qps.iter().max().unwrap()
        )
    };
    lines.push(format!(
        "  slices per frame {}..{}, non-reference frames {non_ref_frames}, long-term IDRs {long_term}, slices with list modification {list_mods}, with ref count override {overrides}, MMCO ops {}, unreadable slice headers {unreadable}, QP {fmt_qp}",
        if min_slices == u32::MAX { 0 } else { min_slices },
        max_slices,
        if mmco.is_empty() {
            "none".to_string()
        } else {
            mmco.iter()
                .map(|(op, n)| format!("{op}x{n}"))
                .collect::<Vec<_>>()
                .join(" ")
        }
    ));
    lines.push(format!(
        "  frame_num {}; POC lsb of the first frames: {}",
        if frame_num_jumps.is_empty() {
            "steps by one as expected".to_string()
        } else {
            format!("jumps: {}", frame_num_jumps.join("; "))
        },
        pocs.join(" ")
    ));
    lines.push("  first frames and the first failing ones:".into());
    lines.extend(detail);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openh264_states_are_named() {
        let t = "OpenH264 encountered an error. Native:34. Decoding State:0. User Message:";
        assert_eq!(
            openh264_state(t),
            "state 0x22 (reference lost, data error concealed)"
        );
        assert_eq!(openh264_state("other"), "other");
    }

    #[test]
    fn report_shows_parameter_sets_and_failing_frames() {
        use v6cast_media::codec::software::{SoftwareDecoder, SoftwareEncoder};
        use v6cast_media::codec::{EncoderConfig, H264Profile, VideoDecoder, VideoEncoder};
        use v6cast_media::{FrameRate, Resolution};

        let r = Resolution::new(320, 192);
        let config = EncoderConfig {
            resolution: r,
            frame_rate: FrameRate::Fps30,
            bitrate_bps: 1_000_000,
            keyframe_interval: std::time::Duration::from_secs(10),
            profile: H264Profile::ConstrainedBaseline,
        };
        let mut enc = SoftwareEncoder::new(&config).unwrap();
        let pattern = crate::pattern::Pattern::new(r, 30);
        let mut aus = Vec::new();
        for i in 0..10u32 {
            if let Some(out) = enc
                .encode(&pattern.frame(i), u64::from(i) * 33_333)
                .unwrap()
            {
                aus.push((i, out.keyframe, out.data));
            }
        }
        // Lose a reference frame: the following ones cannot decode cleanly.
        aus.remove(2);
        let mut dec = SoftwareDecoder::new().unwrap();
        let frames: Vec<Frame<'_>> = aus
            .iter()
            .map(|(i, k, data)| {
                let result = dec.decode(data);
                Frame {
                    index: *i,
                    keyframe: *k,
                    data,
                    decoded: matches!(result, Ok(Some(_))),
                    outcome: match result {
                        Ok(Some(_)) => "openh264 picture".into(),
                        Ok(None) => "openh264 no picture".into(),
                        Err(e) => format!("openh264 error: {}", openh264_state(&e.to_string())),
                    },
                }
            })
            .collect();
        let lines = report(&frames);
        let text = lines.join("\n");
        println!("{text}");
        assert!(text.contains("SPS id 0: Constrained Baseline"), "{text}");
        assert!(text.contains("PPS id 0 (SPS 0): CAVLC"), "{text}");
        assert!(text.contains("frame_num jumps: frame 3"), "{text}");
        assert!(text.contains("frame 0 (keyframe, "), "{text}");
    }

    #[test]
    fn failing_frames_after_the_first_six_are_listed() {
        // Ten copies of an access unit without slices; only frame 8 failed.
        let aud = [0u8, 0, 0, 1, 0x09, 0xf0];
        let frames: Vec<Frame<'_>> = (0..10u32)
            .map(|i| Frame {
                index: i,
                keyframe: false,
                data: &aud,
                decoded: i != 8,
                outcome: if i == 8 {
                    "openh264 error".into()
                } else {
                    "openh264 picture".into()
                },
            })
            .collect();
        let text = report(&frames).join("\n");
        assert!(text.contains("    frame 5 ("), "{text}");
        assert!(text.contains("    frame 8 (6 B): openh264 error"), "{text}");
        assert!(!text.contains("    frame 7 ("), "{text}");
    }
}
