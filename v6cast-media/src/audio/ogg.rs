//! Ogg Opus files (`.opus`, RFC 7845) decoded whole into samples: the
//! application's short sounds, built into the program.
//!
//! The reader takes the Ogg pages of one logical stream, joins their
//! segments into packets, reads the `OpusHead` header (channels, pre-skip,
//! output gain), skips the `OpusTags` and decodes the rest with
//! [`OpusDecoder`]. The decoded samples are 48 kHz interleaved stereo, like
//! the rest of the audio here, with the encoder's pre-skip removed and the
//! end cut where the last page's granule position says. Page checksums are
//! not verified: the files come with the program.

use super::opus::{AudioCodecError, OpusDecoder};
use super::CHANNELS;

const CAPTURE: &[u8; 4] = b"OggS";
/// The fixed part of a page header, up to the segment table.
const PAGE_HEADER: usize = 27;

/// Decodes a whole Ogg Opus file into 48 kHz interleaved stereo samples.
pub fn decode_ogg_opus(file: &[u8]) -> Result<Vec<f32>, AudioCodecError> {
    let (packets, last_granule) = packets(file)?;
    let mut packets = packets.into_iter();
    let head = packets
        .next()
        .ok_or(AudioCodecError::BadInput("an empty Ogg file"))?;
    let head = OpusHead::read(&head)?;
    match packets.next() {
        Some(tags) if tags.starts_with(b"OpusTags") => {}
        _ => return Err(AudioCodecError::BadInput("no OpusTags header")),
    }
    let mut decoder = OpusDecoder::new()?;
    let mut samples = Vec::new();
    for packet in packets {
        samples.extend(decoder.decode(&packet)?);
    }
    let per_frame = CHANNELS as usize;
    let skip = (usize::from(head.pre_skip) * per_frame).min(samples.len());
    samples.drain(..skip);
    // The granule position counts samples per channel from the start,
    // pre-skip included: past it the last packet only pads.
    if let Some(end) = last_granule
        .checked_sub(u64::from(head.pre_skip))
        .and_then(|frames| usize::try_from(frames).ok())
    {
        samples.truncate(end.saturating_mul(per_frame));
    }
    if head.gain_db != 0.0 {
        let gain = 10f32.powf(head.gain_db / 20.0);
        samples.iter_mut().for_each(|s| *s *= gain);
    }
    Ok(samples)
}

/// What the decoder needs from the `OpusHead` packet.
struct OpusHead {
    pre_skip: u16,
    gain_db: f32,
}

impl OpusHead {
    fn read(packet: &[u8]) -> Result<Self, AudioCodecError> {
        if packet.len() < 19 || !packet.starts_with(b"OpusHead") {
            return Err(AudioCodecError::BadInput("no OpusHead header"));
        }
        if packet[8] & 0xf0 != 0 {
            return Err(AudioCodecError::BadInput("an unknown Ogg Opus version"));
        }
        let channels = packet[9];
        let family = packet[18];
        if !(1..=2).contains(&channels) || family != 0 {
            return Err(AudioCodecError::BadInput(
                "only mono and stereo Ogg Opus files are read",
            ));
        }
        let gain = i16::from_le_bytes([packet[16], packet[17]]);
        Ok(Self {
            pre_skip: u16::from_le_bytes([packet[10], packet[11]]),
            // Q7.8 dB.
            gain_db: f32::from(gain) / 256.0,
        })
    }
}

/// The packets of the file's first logical stream, and the granule position
/// of its last page that has one.
fn packets(file: &[u8]) -> Result<(Vec<Vec<u8>>, u64), AudioCodecError> {
    let bad = AudioCodecError::BadInput;
    let mut packets = Vec::new();
    let mut partial = Vec::new();
    let mut serial = None;
    let mut last_granule = 0;
    let mut at = 0;
    while at < file.len() {
        let header = file
            .get(at..at + PAGE_HEADER)
            .ok_or(bad("a cut Ogg page header"))?;
        if &header[..4] != CAPTURE || header[4] != 0 {
            return Err(bad("not an Ogg page"));
        }
        let granule = u64::from_le_bytes(header[6..14].try_into().expect("8 bytes"));
        let page_serial = u32::from_le_bytes(header[14..18].try_into().expect("4 bytes"));
        let count = usize::from(header[26]);
        let table = file
            .get(at + PAGE_HEADER..at + PAGE_HEADER + count)
            .ok_or(bad("a cut Ogg segment table"))?;
        let body_len: usize = table.iter().map(|&n| usize::from(n)).sum();
        let body_at = at + PAGE_HEADER + count;
        let body = file
            .get(body_at..body_at + body_len)
            .ok_or(bad("a cut Ogg page"))?;
        at = body_at + body_len;
        if *serial.get_or_insert(page_serial) != page_serial {
            // Another logical stream: not ours.
            continue;
        }
        // -1: no packet ends on this page.
        if granule != u64::MAX {
            last_granule = granule;
        }
        let mut offset = 0;
        for &len in table {
            let len = usize::from(len);
            partial.extend_from_slice(&body[offset..offset + len]);
            offset += len;
            // A segment shorter than 255 bytes ends its packet.
            if len < 255 {
                packets.push(std::mem::take(&mut partial));
            }
        }
    }
    Ok((packets, last_granule))
}

#[cfg(test)]
mod tests {
    use super::super::opus::OpusEncoder;
    use super::super::SAMPLE_RATE;
    use super::*;

    /// One Ogg page holding `packets` whole.
    fn page(packets: &[&[u8]], granule: u64, sequence: u32) -> Vec<u8> {
        let mut table = Vec::new();
        let mut body = Vec::new();
        for packet in packets {
            let mut left = packet.len();
            while left >= 255 {
                table.push(255);
                left -= 255;
            }
            table.push(left as u8);
            body.extend_from_slice(packet);
        }
        let mut out = Vec::new();
        out.extend_from_slice(CAPTURE);
        out.push(0);
        out.push(if sequence == 0 { 2 } else { 0 });
        out.extend_from_slice(&granule.to_le_bytes());
        out.extend_from_slice(&7u32.to_le_bytes());
        out.extend_from_slice(&sequence.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // checksum, not read
        out.push(table.len() as u8);
        out.extend_from_slice(&table);
        out.extend_from_slice(&body);
        out
    }

    fn head(pre_skip: u16, gain: i16) -> Vec<u8> {
        let mut out = b"OpusHead".to_vec();
        out.extend_from_slice(&[1, 2]);
        out.extend_from_slice(&pre_skip.to_le_bytes());
        out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
        out.extend_from_slice(&gain.to_le_bytes());
        out.push(0);
        out
    }

    /// `seconds` of a stereo tone at `level`, as an Ogg Opus file with the
    /// given pre-skip.
    fn file(seconds: f64, level: f32, pre_skip: u16, gain: i16) -> (Vec<u8>, usize) {
        let frames = (seconds * f64::from(SAMPLE_RATE)) as usize;
        let tone: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let t = i as f32 / SAMPLE_RATE as f32;
                let s = level * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
                [s, s]
            })
            .collect();
        let mut encoder = OpusEncoder::new(96_000).unwrap();
        let packets = encoder.push(&tone, 0).unwrap();
        let mut out = page(&[&head(pre_skip, gain)], 0, 0);
        out.extend(page(&[b"OpusTags\0\0\0\0\0\0\0\0"], 0, 1));
        let data: Vec<&[u8]> = packets.iter().map(|p| p.data.as_slice()).collect();
        // Two pages, the first with no end position, as a long file has.
        let (first, second) = data.split_at(data.len() / 2);
        out.extend(page(first, u64::MAX, 2));
        let end = frames as u64 + u64::from(pre_skip);
        out.extend(page(second, end, 3));
        (out, frames)
    }

    fn peak(samples: &[f32]) -> f32 {
        samples.iter().fold(0.0, |m, s| m.max(s.abs()))
    }

    #[test]
    fn a_file_decodes_to_its_length_without_the_pre_skip() {
        let (file, frames) = file(0.5, 0.5, 312, 0);
        let samples = decode_ogg_opus(&file).unwrap();
        // The encoder kept back its last partial frame: at most 10 ms short.
        let decoded = samples.len() / 2;
        assert!(
            decoded <= frames - 312 && decoded + 480 + 312 >= frames,
            "{decoded} of {frames}"
        );
        assert!((0.3..0.7).contains(&peak(&samples)), "{}", peak(&samples));
    }

    #[test]
    fn the_output_gain_is_applied() {
        let (plain, _) = file(0.3, 0.25, 0, 0);
        // +6 dB in Q7.8.
        let (louder, _) = file(0.3, 0.25, 0, 6 * 256);
        let ratio =
            peak(&decode_ogg_opus(&louder).unwrap()) / peak(&decode_ogg_opus(&plain).unwrap());
        assert!((1.9..2.1).contains(&ratio), "{ratio}");
    }

    #[test]
    fn a_packet_longer_than_a_segment_is_joined() {
        let long = vec![0u8; 600];
        let pages = page(&[&long, b"x"], 0, 0);
        let (packets, _) = packets(&pages).unwrap();
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[0].len(), 600);
    }

    #[test]
    fn what_is_not_an_ogg_opus_file_is_refused() {
        assert!(decode_ogg_opus(b"").is_err());
        assert!(decode_ogg_opus(b"RIFF....WAVEfmt ").is_err());
        let (file, _) = file(0.1, 0.5, 0, 0);
        assert!(decode_ogg_opus(&file[..file.len() - 10]).is_err());
        let mut not_opus = page(&[b"OpusHeax\x01\x02\0\0\0\0\0\0\0\0\0"], 0, 0);
        not_opus.extend(page(&[b"OpusTags"], 0, 1));
        assert!(decode_ogg_opus(&not_opus).is_err());
    }
}
