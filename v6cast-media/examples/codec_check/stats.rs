//! Small numeric helpers: summaries, PSNR, differences.

use v6cast_media::YuvFrame;

/// avg / p95 / max of a series of milliseconds (or anything).
#[derive(Debug, Clone, Copy, Default)]
pub struct Summary {
    pub count: usize,
    pub avg: f64,
    pub p95: f64,
    pub max: f64,
    pub min: f64,
}

impl Summary {
    pub fn of(values: &[f64]) -> Self {
        if values.is_empty() {
            return Self::default();
        }
        let mut sorted = values.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let p95_index = ((sorted.len() as f64 * 0.95).ceil() as usize).clamp(1, sorted.len()) - 1;
        Self {
            count: sorted.len(),
            avg: sorted.iter().sum::<f64>() / sorted.len() as f64,
            p95: sorted[p95_index],
            max: sorted[sorted.len() - 1],
            min: sorted[0],
        }
    }

    pub fn ms(&self) -> String {
        if self.count == 0 {
            return "none".into();
        }
        format!(
            "avg {:.2} ms, p95 {:.2} ms, max {:.2} ms (n={})",
            self.avg, self.p95, self.max, self.count
        )
    }
}

/// PSNR in dB of two equal-length planes (99 when identical).
pub fn psnr(a: &[u8], b: &[u8]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let se: u64 = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| {
            let d = i64::from(x) - i64::from(y);
            (d * d) as u64
        })
        .sum();
    if se == 0 {
        return 99.0;
    }
    let mse = se as f64 / a.len() as f64;
    (10.0 * (255.0 * 255.0 / mse).log10()).min(99.0)
}

/// (PSNR Y, PSNR of U and V together) of two frames of the same size.
pub fn psnr_frames(a: &YuvFrame, b: &YuvFrame) -> Option<(f64, f64)> {
    if a.resolution() != b.resolution() {
        return None;
    }
    let y = psnr(a.y(), b.y());
    let mut ca = a.u().to_vec();
    ca.extend_from_slice(a.v());
    let mut cb = b.u().to_vec();
    cb.extend_from_slice(b.v());
    Some((y, psnr(&ca, &cb)))
}

/// Largest per-byte difference of two frames (None when sizes differ).
pub fn max_diff(a: &YuvFrame, b: &YuvFrame) -> Option<u8> {
    if a.resolution() != b.resolution() {
        return None;
    }
    Some(
        a.as_bytes()
            .iter()
            .zip(b.as_bytes())
            .map(|(&x, &y)| x.abs_diff(y))
            .max()
            .unwrap_or(0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_and_psnr() {
        let s = Summary::of(&[1.0, 2.0, 3.0, 4.0, 100.0]);
        assert_eq!((s.avg, s.p95, s.max, s.min), (22.0, 100.0, 100.0, 1.0));
        assert_eq!(psnr(&[1, 2, 3], &[1, 2, 3]), 99.0);
        let p = psnr(&[0; 100], &[1; 100]);
        assert!((p - 48.13).abs() < 0.01, "{p}");
    }
}
