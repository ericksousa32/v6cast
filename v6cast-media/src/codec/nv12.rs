//! NV12 (luma plane, then interleaved UV) to and from I420, for backends
//! whose surfaces are NV12 with a row pitch and padded rows.

use crate::frame::YuvFrame;
use crate::scale::Resolution;

/// Writes `frame` into an NV12 destination whose luma rows are `pitch` bytes
/// apart and whose UV plane starts `uv_offset` bytes in. Panics if `dst` is
/// too small (callers size it from the same numbers).
pub fn write(frame: &YuvFrame, dst: &mut [u8], pitch: usize, uv_offset: usize) {
    let r = frame.resolution();
    let (w, h) = (r.width as usize, r.height as usize);
    let (y, u, v) = (frame.y(), frame.u(), frame.v());
    for row in 0..h {
        dst[row * pitch..row * pitch + w].copy_from_slice(&y[row * w..row * w + w]);
    }
    let cw = w / 2;
    for row in 0..h / 2 {
        let line = &mut dst[uv_offset + row * pitch..uv_offset + row * pitch + w];
        let (us, vs) = (&u[row * cw..row * cw + cw], &v[row * cw..row * cw + cw]);
        for (pair, (&ub, &vb)) in line
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(us.iter().zip(vs))
        {
            pair[0] = ub;
            pair[1] = vb;
        }
    }
}

/// Reads the top-left `size` of an NV12 picture (layout as in [`write`]) as
/// an I420 frame. `Err` says why the buffer does not fit.
pub fn read(
    src: &[u8],
    pitch: usize,
    uv_offset: usize,
    size: Resolution,
) -> Result<YuvFrame, String> {
    let (w, h) = (size.width as usize, size.height as usize);
    if w == 0 || h == 0 || w % 2 == 1 || h % 2 == 1 {
        return Err(format!("bad picture size {w}x{h}"));
    }
    let need = uv_offset + (h / 2 - 1) * pitch + w;
    if pitch < w || uv_offset < (h - 1) * pitch + w || src.len() < need {
        return Err(format!(
            "NV12 buffer of {} bytes (pitch {pitch}, UV at {uv_offset}) is too small for {w}x{h}",
            src.len()
        ));
    }
    let mut data = vec![0u8; w * h * 3 / 2];
    let (y, uv) = data.split_at_mut(w * h);
    let (u, v) = uv.split_at_mut(w * h / 4);
    for row in 0..h {
        y[row * w..row * w + w].copy_from_slice(&src[row * pitch..row * pitch + w]);
    }
    let cw = w / 2;
    for row in 0..h / 2 {
        let line = &src[uv_offset + row * pitch..uv_offset + row * pitch + w];
        for (i, pair) in line.as_chunks::<2>().0.iter().enumerate() {
            u[row * cw + i] = pair[0];
            v[row * cw + i] = pair[1];
        }
    }
    YuvFrame::from_i420(size, data).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_with_pitch_and_padded_rows() {
        let r = Resolution::new(6, 4);
        let frame = YuvFrame::from_i420(r, (0..36u8).collect()).unwrap();
        let (pitch, rows) = (8, 6);
        let mut buf = vec![0xAA; pitch * rows * 3 / 2];
        write(&frame, &mut buf, pitch, pitch * rows);
        assert_eq!(&buf[..6], &[0, 1, 2, 3, 4, 5]);
        // First UV pair: U[0]=24, V[0]=30.
        assert_eq!(&buf[pitch * rows..pitch * rows + 2], &[24, 30]);
        assert_eq!(read(&buf, pitch, pitch * rows, r).unwrap(), frame);
    }

    #[test]
    fn short_buffers_are_refused() {
        let r = Resolution::new(4, 4);
        assert!(read(&[0; 10], 4, 16, r).is_err());
        assert!(read(&[0; 64], 2, 16, r).is_err());
        assert!(read(&[0; 64], 4, 8, r).is_err());
    }
}
