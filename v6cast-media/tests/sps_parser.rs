//! The SPS picture-size reader (`codec::h264::sps_resolution`) against a
//! writer written from the H.264 syntax (7.3.2.1.1), independent of the
//! reader: High-profile chroma formats and scaling lists, POC types, field
//! coding, cropping units, truncation, junk and emulation prevention. The
//! reader decides which decoder a stream gets, so a wrong size or a panic here
//! sends a small stream to the GPU or kills the viewer.

use v6cast_media::codec::h264::{sps_payloads, sps_resolution};
use v6cast_media::Resolution;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u32) -> u32 {
        (self.next() % u64::from(n)) as u32
    }

    fn chance(&mut self, percent: u32) -> bool {
        self.below(100) < percent
    }
}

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

    fn ue(&mut self, v: u64) -> &mut Self {
        let code = v + 1;
        let bits = 64 - code.leading_zeros();
        for _ in 1..bits {
            self.bit(0);
        }
        for i in (0..bits).rev() {
            self.bit(((code >> i) & 1) as u32);
        }
        self
    }

    fn se(&mut self, v: i64) -> &mut Self {
        let k = if v > 0 { 2 * v - 1 } else { -2 * v };
        self.ue(k as u64)
    }

    /// profile, constraint byte, level, the bits, a stop bit.
    fn payload(&mut self, profile_idc: u8) -> Vec<u8> {
        self.bit(1);
        let mut out = vec![profile_idc, 0, 40];
        out.extend(&self.bytes);
        out
    }
}

/// Writes `scaling_list()` the way 7.3.2.1.1.1 reads it: after a delta that
/// makes nextScale 0 the rest of the list is implied and nothing more is sent.
fn scaling_list(w: &mut BitWriter, rng: &mut Rng, size: usize) {
    let (mut last, mut next) = (8i64, 8i64);
    let zero_at = if rng.chance(30) {
        Some(rng.below(size as u32) as usize)
    } else {
        None
    };
    for j in 0..size {
        if next == 0 {
            break;
        }
        let delta = if Some(j) == zero_at {
            -last
        } else {
            i64::from(rng.below(9)) - 4
        };
        w.se(delta);
        next = (last + delta + 256).rem_euclid(256);
        if next != 0 {
            last = next;
        }
    }
}

#[derive(Debug, Clone)]
struct Spec {
    profile: u8,
    chroma: u32,
    separate: bool,
    scaling: bool,
    poc_type: u32,
    cycle: u32,
    width_mbs: u32,
    map_units: u32,
    frame_mbs_only: bool,
    crop: Option<[u32; 4]>,
}

const HIGH: [u8; 13] = [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135];

impl Spec {
    fn random(rng: &mut Rng) -> Self {
        let high = rng.chance(70);
        let profile = if high {
            HIGH[rng.below(HIGH.len() as u32) as usize]
        } else {
            [66, 77, 88][rng.below(3) as usize]
        };
        let chroma = if high { rng.below(4) } else { 1 };
        let separate = high && chroma == 3 && rng.chance(40);
        let frame_mbs_only = rng.chance(60);
        let width_mbs = 1 + rng.below(300);
        let map_units = 1 + rng.below(120);
        let crop = rng.chance(60).then(|| {
            // Small enough to leave a picture: at most 3 units per side.
            [rng.below(4), rng.below(4), rng.below(4), rng.below(4)]
        });
        Spec {
            profile,
            chroma,
            separate,
            scaling: high && rng.chance(60),
            poc_type: rng.below(3),
            cycle: [0, 1, 3, 255][rng.below(4) as usize],
            width_mbs,
            map_units,
            frame_mbs_only,
            crop,
        }
    }

    /// The size from the standard's formulas (7-8 .. 7-22), not from the reader.
    fn expected(&self) -> Resolution {
        let chroma_array_type = if self.separate { 0 } else { self.chroma };
        let (sub_w, sub_h) = match chroma_array_type {
            1 => (2, 2),
            2 => (2, 1),
            _ => (1, 1), // 4:4:4, and ChromaArrayType 0 crops in luma samples
        };
        let field = if self.frame_mbs_only { 1 } else { 2 };
        let (unit_x, unit_y) = (sub_w, sub_h * field);
        let [l, r, t, b] = self.crop.unwrap_or([0; 4]);
        let w = self.width_mbs * 16 - unit_x * (l + r);
        let h = self.map_units * field * 16 - unit_y * (t + b);
        Resolution::new(w, h)
    }

    fn write(&self, rng: &mut Rng) -> Vec<u8> {
        let mut w = BitWriter::default();
        w.ue(u64::from(rng.below(32))); // seq_parameter_set_id
        if HIGH.contains(&self.profile) {
            w.ue(u64::from(self.chroma));
            if self.chroma == 3 {
                w.bit(u32::from(self.separate));
            }
            w.ue(u64::from(rng.below(7))).ue(u64::from(rng.below(7))); // bit depths
            w.bit(0); // qpprime_y_zero_transform_bypass_flag
            w.bit(u32::from(self.scaling));
            if self.scaling {
                let lists = if self.chroma == 3 { 12 } else { 8 };
                for i in 0..lists {
                    let present = rng.chance(50);
                    w.bit(u32::from(present));
                    if present {
                        scaling_list(&mut w, rng, if i < 6 { 16 } else { 64 });
                    }
                }
            }
        }
        w.ue(u64::from(rng.below(13))); // log2_max_frame_num_minus4
        w.ue(u64::from(self.poc_type));
        match self.poc_type {
            0 => {
                w.ue(u64::from(rng.below(13)));
            }
            1 => {
                // Offsets are any 32-bit values; big ones are long runs of
                // zero bits, which is where emulation prevention bytes appear.
                let offset = |rng: &mut Rng| {
                    if rng.chance(40) {
                        (1 << 24) + i64::from(rng.below(1 << 20))
                    } else {
                        i64::from(rng.below(41)) - 20
                    }
                };
                w.bit(rng.below(2));
                w.se(offset(rng));
                w.se(offset(rng));
                w.ue(u64::from(self.cycle));
                for _ in 0..self.cycle {
                    w.se(offset(rng));
                }
            }
            _ => {}
        }
        w.ue(u64::from(rng.below(17))); // max_num_ref_frames
        w.bit(rng.below(2)); // gaps_in_frame_num_value_allowed_flag
        w.ue(u64::from(self.width_mbs - 1));
        w.ue(u64::from(self.map_units - 1));
        w.bit(u32::from(self.frame_mbs_only));
        if !self.frame_mbs_only {
            w.bit(rng.below(2)); // mb_adaptive_frame_field_flag
        }
        w.bit(rng.below(2)); // direct_8x8_inference_flag
        match self.crop {
            Some(c) => {
                w.bit(1);
                for v in c {
                    w.ue(u64::from(v));
                }
            }
            None => {
                w.bit(0);
            }
        }
        w.payload(self.profile)
    }
}

/// Inserts the emulation prevention byte where 00 00 0x (x <= 3) would appear.
fn escape(rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

#[test]
fn the_size_follows_the_standard_for_every_profile_and_chroma_format() {
    let mut rng = Rng(0x5eed_1234_abcd_ef01);
    let mut by_chroma = [0u32; 4];
    let mut with_scaling = 0;
    for n in 0..6000 {
        let spec = Spec::random(&mut rng);
        let payload = spec.write(&mut rng);
        assert_eq!(
            sps_resolution(&payload),
            Some(spec.expected()),
            "case {n}: {spec:?}"
        );
        by_chroma[spec.chroma as usize] += 1;
        with_scaling += u32::from(spec.scaling);
    }
    // The generator really reached every branch.
    assert!(by_chroma.iter().all(|c| *c > 100), "{by_chroma:?}");
    assert!(with_scaling > 500, "{with_scaling}");
}

#[test]
fn emulation_prevention_bytes_do_not_change_the_size() {
    let mut rng = Rng(0x0bad_cafe_0000_0001);
    let mut escaped = 0;
    for n in 0..3000 {
        let spec = Spec::random(&mut rng);
        let payload = spec.write(&mut rng);
        let mut wire = payload[..3].to_vec();
        wire.extend(escape(&payload[3..]));
        escaped += usize::from(wire.len() != payload.len());
        assert_eq!(
            sps_resolution(&wire),
            Some(spec.expected()),
            "case {n}: {spec:?}"
        );
    }
    assert!(escaped > 20, "only {escaped} cases had an escape byte");
}

#[test]
fn a_truncated_sps_is_unknown_or_right_never_another_size() {
    let mut rng = Rng(0x7777_0000_1111_2222);
    for n in 0..400 {
        let spec = Spec::random(&mut rng);
        let payload = spec.write(&mut rng);
        for cut in 0..=payload.len() {
            match sps_resolution(&payload[..cut]) {
                None => {}
                // Cut after the cropping fields: nothing the reader needs is missing.
                Some(r) => assert_eq!(r, spec.expected(), "case {n}, cut {cut}/{}", payload.len()),
            }
        }
        assert_eq!(
            sps_resolution(&payload[..payload.len()]),
            Some(spec.expected())
        );
    }
}

#[test]
fn junk_never_panics_and_a_size_is_never_zero() {
    let mut rng = Rng(0x1357_9bdf_2468_ace0);
    let mut some = 0;
    for _ in 0..100_000 {
        let len = rng.below(48) as usize;
        let mut data: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        if rng.chance(50) && !data.is_empty() {
            data[0] = if rng.chance(50) {
                HIGH[rng.below(13) as usize]
            } else {
                66
            };
        }
        if let Some(r) = sps_resolution(&data) {
            some += 1;
            assert!(r.width > 0 && r.height > 0, "{data:02x?}");
        }
    }
    assert!(some > 0, "no junk parsed at all: the test proves nothing");

    // Single flipped bits of valid SPSs.
    for _ in 0..100 {
        let spec = Spec::random(&mut rng);
        let payload = spec.write(&mut rng);
        for bit in 0..payload.len() * 8 {
            let mut flipped = payload.clone();
            flipped[bit / 8] ^= 0x80 >> (bit % 8);
            if let Some(r) = sps_resolution(&flipped) {
                assert!(r.width > 0 && r.height > 0);
            }
        }
    }
}

#[test]
fn absurd_values_are_unknown_not_a_panic() {
    let build = |f: &dyn Fn(&mut BitWriter)| {
        let mut w = BitWriter::default();
        f(&mut w);
        w.payload(66)
    };
    // profile 66: id, log2_max_frame_num, POC type 2, refs, gaps, then the size.
    let head = |w: &mut BitWriter| {
        w.ue(0).ue(0).ue(2).ue(1).bit(0);
    };
    let tail = |w: &mut BitWriter| {
        w.bit(1).bit(1).bit(0); // frame_mbs_only, direct_8x8, no cropping
    };
    // 2^31 macroblocks wide: 2^35 pixels, not a u32.
    let p = build(&|w| {
        head(w);
        w.ue((1 << 31) - 1).ue(0);
        tail(w);
    });
    assert_eq!(sps_resolution(&p), None);
    // The largest Exp-Golomb value that fits 32 bits worth of zeros.
    let p = build(&|w| {
        head(w);
        w.ue(u64::from(u32::MAX) - 1).ue(0);
        tail(w);
    });
    assert_eq!(sps_resolution(&p), None);
    // 32 leading zeros is not a valid code.
    let p = build(&|w| {
        head(w);
        for _ in 0..40 {
            w.bit(0);
        }
    });
    assert_eq!(sps_resolution(&p), None);
    // A POC type 1 cycle of 256 entries is above the limit of 255.
    let p = build(&|w| {
        w.ue(0).ue(0).ue(1).bit(0).se(0).se(0).ue(256);
        for _ in 0..256 {
            w.se(0);
        }
        w.ue(1).bit(0).ue(0).ue(0);
        tail(w);
    });
    assert_eq!(sps_resolution(&p), None);
    // 255 entries are fine.
    let p = build(&|w| {
        w.ue(0).ue(0).ue(1).bit(0).se(0).se(0).ue(255);
        for _ in 0..255 {
            w.se(0);
        }
        w.ue(1).bit(0).ue(19).ue(11);
        tail(w);
    });
    assert_eq!(sps_resolution(&p), Some(Resolution::new(320, 192)));
    // Cropping that leaves nothing, and cropping that overshoots.
    for crop in [[4, 4, 0, 0], [0, 0, 4, 4], [9, 9, 0, 0]] {
        let p = build(&|w| {
            head(w);
            w.ue(0).ue(0).bit(1).bit(1).bit(1); // 16x16, cropping follows
            for v in crop {
                w.ue(v);
            }
        });
        assert_eq!(sps_resolution(&p), None, "{crop:?}");
    }
    // chroma_format_idc above 3.
    let mut w = BitWriter::default();
    w.ue(0).ue(4);
    assert_eq!(sps_resolution(&w.payload(100)), None);
    // Profile 100 with nothing after the profile bytes.
    assert_eq!(sps_resolution(&[100, 0, 40]), None);
    assert_eq!(sps_resolution(&[100]), None);
    assert_eq!(sps_resolution(&[]), None);
}

#[test]
fn sps_payloads_finds_every_sps_and_survives_odd_input() {
    let sps_a = vec![0x42, 0xc0, 0x1e, 0xaa, 0xbb];
    let sps_b = vec![0x42, 0xc0, 0x28, 0xcc];
    let mut au = vec![0, 0, 0, 1, 0x67];
    au.extend(&sps_a);
    au.extend([0, 0, 1, 0x68, 0xce]); // PPS behind a 3-byte start code
    au.extend([0, 0, 0, 1, 0x67]);
    au.extend(&sps_b);
    au.extend([0, 0, 0, 1, 0x65, 0x88, 0x84]);
    let found = sps_payloads(&au);
    assert_eq!(found.len(), 2);
    assert_eq!(&found[0][..sps_a.len()], &sps_a[..]);
    assert_eq!(&found[1][..sps_b.len()], &sps_b[..]);
    // The last SPS of the access unit is the one in force (FallbackDecoder).
    assert_eq!(found.last().unwrap()[..3], sps_b[..3]);

    // An SPS right at the end of the buffer, and a bare header.
    assert_eq!(sps_payloads(&[0, 0, 1, 0x67, 1, 2]).len(), 1);
    assert_eq!(sps_payloads(&[0, 0, 1, 0x67]).len(), 1);
    assert!(sps_payloads(&[0, 0, 1, 0x67])[0].is_empty());
    // Junk and degenerate buffers.
    for data in [
        &[][..],
        &[0][..],
        &[0, 0, 1][..],
        &[0, 0, 1, 0, 0, 1][..],
        &[0, 0, 1, 0, 0, 1, 0x67][..],
        &[1, 1, 1, 1][..],
        &[0, 0, 0, 0, 0, 0, 1][..],
    ] {
        let _ = sps_payloads(data);
    }
    let mut rng = Rng(0x2222_3333_4444_5555);
    for _ in 0..50_000 {
        let len = rng.below(40) as usize;
        let data: Vec<u8> = (0..len)
            .map(|_| [0u8, 0, 0, 1, 0x67, 0x42, 0xff][rng.below(7) as usize])
            .collect();
        for p in sps_payloads(&data) {
            let _ = sps_resolution(p);
        }
    }
}
