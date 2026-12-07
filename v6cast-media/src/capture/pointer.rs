//! Drawing the mouse pointer into a captured BGRA image.
//!
//! Desktop Duplication hands the desktop image without the pointer, and the
//! pointer's shape and position separately; the capture draws it in before
//! converting and takes it out again afterwards, because the next frame may
//! only move the pointer over the same desktop image. The three shape kinds
//! are those of Windows cursors (and of `DXGI_OUTDUPL_POINTER_SHAPE_TYPE`).

/// How a pointer shape's pixels combine with the desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PointerKind {
    /// 1 bit per pixel, two masks one after the other: AND, then XOR. The
    /// shape's rows hold both, so the pointer is half as tall as the data.
    Monochrome,
    /// 32-bit BGRA, blended with its alpha.
    Color,
    /// 32-bit BGRA whose alpha is a mask: 0 replaces the desktop pixel with
    /// the shape's colour, 0xFF XORs the colour into the desktop pixel.
    MaskedColor,
}

/// A pointer shape as Windows describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PointerShape {
    pub kind: PointerKind,
    /// Width in pixels.
    pub width: u32,
    /// Height of the data in rows (twice the pointer's height for
    /// [`PointerKind::Monochrome`]).
    pub height: u32,
    /// Bytes per row of `data`.
    pub pitch: usize,
    pub data: Vec<u8>,
}

impl PointerShape {
    /// Height of the drawn pointer.
    fn visible_height(&self) -> u32 {
        match self.kind {
            PointerKind::Monochrome => self.height / 2,
            PointerKind::Color | PointerKind::MaskedColor => self.height,
        }
    }
}

/// A BGRA image being drawn on.
pub(crate) struct Canvas<'a> {
    pub data: &'a mut [u8],
    /// Bytes per row.
    pub stride: usize,
    pub width: u32,
    pub height: u32,
}

/// The pixels the pointer covered, to put back with [`restore`].
#[derive(Debug, Default)]
pub(crate) struct Patch {
    x: usize,
    y: usize,
    width: usize,
    rows: Vec<u8>,
}

impl Patch {
    fn height(&self) -> usize {
        if self.width == 0 {
            0
        } else {
            self.rows.len() / (self.width * 4)
        }
    }
}

/// Draws `shape` with its top-left corner at (`x`, `y`) of the image (it may
/// stick out of any side) and returns what it covered.
pub(crate) fn draw(canvas: &mut Canvas<'_>, shape: &PointerShape, x: i32, y: i32) -> Patch {
    let w = i64::from(shape.width);
    let h = i64::from(shape.visible_height());
    let x0 = i64::from(x).max(0);
    let y0 = i64::from(y).max(0);
    let x1 = (i64::from(x) + w).min(i64::from(canvas.width));
    let y1 = (i64::from(y) + h).min(i64::from(canvas.height));
    if x0 >= x1 || y0 >= y1 {
        return Patch::default();
    }
    let (x0, y0, x1, y1) = (x0 as usize, y0 as usize, x1 as usize, y1 as usize);
    // The covered area's position within the shape.
    let sx0 = (x0 as i64 - i64::from(x)) as usize;
    let sy0 = (y0 as i64 - i64::from(y)) as usize;
    let width = x1 - x0;
    let mut patch = Patch {
        x: x0,
        y: y0,
        width,
        rows: Vec::with_capacity(width * 4 * (y1 - y0)),
    };
    let half = shape.visible_height() as usize;
    for row in 0..(y1 - y0) {
        let start = (y0 + row) * canvas.stride + x0 * 4;
        let Some(pixels) = canvas.data.get_mut(start..start + width * 4) else {
            break;
        };
        patch.rows.extend_from_slice(pixels);
        let sy = sy0 + row;
        for col in 0..width {
            let sx = sx0 + col;
            let dst = &mut pixels[col * 4..col * 4 + 3];
            match shape.kind {
                PointerKind::Monochrome => {
                    let bit = |r: usize| {
                        shape
                            .data
                            .get(r * shape.pitch + sx / 8)
                            .map_or(0, |b| (b >> (7 - sx % 8)) & 1)
                    };
                    let and = bit(sy);
                    let xor = bit(sy + half);
                    for c in dst.iter_mut() {
                        if and == 0 {
                            *c = 0;
                        }
                        if xor == 1 {
                            *c ^= 0xFF;
                        }
                    }
                }
                PointerKind::Color | PointerKind::MaskedColor => {
                    let at = sy * shape.pitch + sx * 4;
                    let Some(src) = shape.data.get(at..at + 4) else {
                        continue;
                    };
                    let alpha = src[3];
                    for (c, &s) in dst.iter_mut().zip(&src[..3]) {
                        *c = match shape.kind {
                            PointerKind::MaskedColor if alpha == 0 => s,
                            PointerKind::MaskedColor => *c ^ s,
                            _ => blend(s, *c, alpha),
                        };
                    }
                }
            }
        }
    }
    patch
}

/// `src` over `dst` with `alpha` (straight, not premultiplied), rounded.
fn blend(src: u8, dst: u8, alpha: u8) -> u8 {
    let a = u32::from(alpha);
    ((u32::from(src) * a + u32::from(dst) * (255 - a) + 127) / 255) as u8
}

/// Puts back what [`draw`] covered.
pub(crate) fn restore(canvas: &mut Canvas<'_>, patch: &Patch) {
    let row_bytes = patch.width * 4;
    for row in 0..patch.height() {
        let start = (patch.y + row) * canvas.stride + patch.x * 4;
        if let Some(pixels) = canvas.data.get_mut(start..start + row_bytes) {
            pixels.copy_from_slice(&patch.rows[row * row_bytes..(row + 1) * row_bytes]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: u32, height: u32, fill: [u8; 4]) -> Vec<u8> {
        fill.repeat((width * height) as usize)
    }

    fn pixel(data: &[u8], stride: usize, x: usize, y: usize) -> [u8; 4] {
        let at = y * stride + x * 4;
        data[at..at + 4].try_into().unwrap()
    }

    /// A 8x2 monochrome pointer: first row black (AND 0, XOR 0), second row
    /// half transparent (AND 1, XOR 0) and half inverting (AND 1, XOR 1).
    fn monochrome() -> PointerShape {
        PointerShape {
            kind: PointerKind::Monochrome,
            width: 8,
            height: 4,
            pitch: 1,
            data: vec![0x00, 0xFF, 0x00, 0x0F],
        }
    }

    #[test]
    fn monochrome_masks_blacken_keep_and_invert() {
        let (w, h) = (10u32, 4u32);
        let stride = w as usize * 4;
        let mut data = image(w, h, [10, 20, 30, 255]);
        let original = data.clone();
        let mut canvas = Canvas {
            data: &mut data,
            stride,
            width: w,
            height: h,
        };
        let patch = draw(&mut canvas, &monochrome(), 1, 1);
        assert_eq!(pixel(&data, stride, 1, 1), [0, 0, 0, 255], "black");
        assert_eq!(pixel(&data, stride, 8, 1), [0, 0, 0, 255], "black");
        assert_eq!(pixel(&data, stride, 1, 2), [10, 20, 30, 255], "kept");
        assert_eq!(pixel(&data, stride, 8, 2), [245, 235, 225, 255], "inverted");
        assert_eq!(pixel(&data, stride, 0, 1), [10, 20, 30, 255], "outside");
        assert_eq!(pixel(&data, stride, 1, 3), [10, 20, 30, 255], "below");
        let mut canvas = Canvas {
            data: &mut data,
            stride,
            width: w,
            height: h,
        };
        restore(&mut canvas, &patch);
        assert_eq!(data, original);
    }

    #[test]
    fn colour_pointers_blend_with_their_alpha() {
        let shape = PointerShape {
            kind: PointerKind::Color,
            width: 3,
            height: 1,
            pitch: 12,
            data: vec![200, 100, 0, 255, 200, 100, 0, 0, 200, 100, 0, 128],
        };
        let stride = 16;
        let mut data = image(4, 1, [0, 0, 100, 255]);
        let mut canvas = Canvas {
            data: &mut data,
            stride,
            width: 4,
            height: 1,
        };
        draw(&mut canvas, &shape, 0, 0);
        assert_eq!(pixel(&data, stride, 0, 0), [200, 100, 0, 255], "opaque");
        assert_eq!(pixel(&data, stride, 1, 0), [0, 0, 100, 255], "transparent");
        assert_eq!(pixel(&data, stride, 2, 0), [100, 50, 50, 255], "half");
    }

    #[test]
    fn masked_colour_replaces_or_xors() {
        let shape = PointerShape {
            kind: PointerKind::MaskedColor,
            width: 2,
            height: 1,
            pitch: 8,
            data: vec![1, 2, 3, 0, 0xFF, 0x0F, 0, 0xFF],
        };
        let mut data = image(2, 1, [0xF0, 0xF0, 0xF0, 255]);
        let mut canvas = Canvas {
            data: &mut data,
            stride: 8,
            width: 2,
            height: 1,
        };
        draw(&mut canvas, &shape, 0, 0);
        assert_eq!(pixel(&data, 8, 0, 0), [1, 2, 3, 255]);
        assert_eq!(pixel(&data, 8, 1, 0), [0x0F, 0xFF, 0xF0, 255]);
    }

    #[test]
    fn pointers_partly_outside_are_clipped_and_restored() {
        let (w, h) = (6u32, 3u32);
        // Rows padded past the width, as mapped textures often are.
        let stride = 32;
        let mut data = vec![7u8; stride * h as usize];
        let original = data.clone();
        for (x, y) in [(-4, -1), (4, 2), (-8, 0), (6, 0), (0, 3), (-3, 1)] {
            let mut canvas = Canvas {
                data: &mut data,
                stride,
                width: w,
                height: h,
            };
            let patch = draw(&mut canvas, &monochrome(), x, y);
            restore(&mut canvas, &patch);
            assert_eq!(data, original, "pointer at ({x}, {y})");
        }
        let mut canvas = Canvas {
            data: &mut data,
            stride,
            width: w,
            height: h,
        };
        // Only its last 4 columns and first row show at (-4, 2).
        draw(&mut canvas, &monochrome(), -4, 2);
        assert_eq!(pixel(&data, stride, 3, 2), [0, 0, 0, 7]);
        assert_eq!(pixel(&data, stride, 4, 2), [7, 7, 7, 7]);
        // Padding past the width is untouched.
        assert!(data[w as usize * 4..stride].iter().all(|&b| b == 7));
    }
}
