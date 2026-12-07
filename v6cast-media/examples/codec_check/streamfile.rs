//! Encoded streams saved by encode cases for the decode cases.
//!
//! Layout: `V6CS`, frame rate (u32 LE), then records: length (u32), source
//! frame index (u32), width and height (u16 each), the access unit.

use std::io::{Read, Write};
use std::path::Path;

use v6cast_media::Resolution;

pub struct Record {
    pub index: u32,
    pub resolution: Resolution,
    pub data: Vec<u8>,
}

pub struct Stream {
    pub fps: u32,
    pub records: Vec<Record>,
}

impl Stream {
    pub fn new(fps: u32) -> Self {
        Self {
            fps,
            records: Vec::new(),
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
        out.write_all(b"V6CS")?;
        out.write_all(&self.fps.to_le_bytes())?;
        for r in &self.records {
            out.write_all(&(r.data.len() as u32).to_le_bytes())?;
            out.write_all(&r.index.to_le_bytes())?;
            out.write_all(&(r.resolution.width as u16).to_le_bytes())?;
            out.write_all(&(r.resolution.height as u16).to_le_bytes())?;
            out.write_all(&r.data)?;
        }
        out.flush()
    }

    pub fn load(path: &Path) -> std::io::Result<Self> {
        let mut bytes = Vec::new();
        std::fs::File::open(path)?.read_to_end(&mut bytes)?;
        let bad =
            || std::io::Error::new(std::io::ErrorKind::InvalidData, "not a codec_check stream");
        if bytes.len() < 8 || &bytes[..4] != b"V6CS" {
            return Err(bad());
        }
        let u32_at = |b: &[u8], i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        let u16_at = |b: &[u8], i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let fps = u32_at(&bytes, 4);
        let mut records = Vec::new();
        let mut i = 8;
        while i + 12 <= bytes.len() {
            let len = u32_at(&bytes, i) as usize;
            let index = u32_at(&bytes, i + 4);
            let w = u16_at(&bytes, i + 8);
            let h = u16_at(&bytes, i + 10);
            i += 12;
            let data = bytes.get(i..i + len).ok_or_else(bad)?.to_vec();
            i += len;
            records.push(Record {
                index,
                resolution: Resolution::new(u32::from(w), u32::from(h)),
                data,
            });
        }
        Ok(Self { fps, records })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_and_load() {
        let mut s = Stream::new(60);
        s.records.push(Record {
            index: 3,
            resolution: Resolution::new(1366, 768),
            data: vec![0, 0, 1, 0x65, 9],
        });
        let path = std::env::temp_dir().join(format!("v6cs-test-{}", std::process::id()));
        s.save(&path).unwrap();
        let back = Stream::load(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(back.fps, 60);
        assert_eq!(back.records[0].index, 3);
        assert_eq!(back.records[0].resolution, Resolution::new(1366, 768));
        assert_eq!(back.records[0].data, vec![0, 0, 1, 0x65, 9]);
    }
}
