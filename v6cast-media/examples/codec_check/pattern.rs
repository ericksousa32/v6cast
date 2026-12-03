//! Deterministic desktop-like test frames.
//!
//! A frame depends only on (resolution, frame rate, index), so a decoder
//! check can rebuild the source of any frame to measure PSNR. The content
//! mixes what a shared screen shows: a static desktop with text, a window
//! with text sliding across, a scrolling text column and a "video" area
//! whose pixels change every frame (so the encoder has to spend bits and
//! its rate control gets tested).

use v6cast_media::{Resolution, YuvFrame};

fn hash(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^ (x >> 16)
}

/// Text-like luma: `ink` glyph pixels on `paper`, 8x16 cells with 5x9
/// glyphs, some cells blank like spaces.
fn text_tile(w: usize, h: usize, seed: u32, paper: u8, ink: u8) -> Vec<u8> {
    let mut out = vec![paper; w * h];
    for y in 0..h {
        let (cy, gy) = (y / 16, y % 16);
        if !(4..13).contains(&gy) {
            continue;
        }
        for x in 0..w {
            let (cx, gx) = (x / 8, x % 8);
            if !(1..6).contains(&gx) {
                continue;
            }
            let cell =
                hash(seed ^ (cy as u32).wrapping_mul(7919) ^ (cx as u32).wrapping_mul(104_729));
            // Line ends and spaces.
            if cell.is_multiple_of(7) || (cx as u32 + cy as u32 * 3) % 23 > 17 {
                continue;
            }
            let bit = (gy - 4) * 5 + (gx - 1);
            let glyph = hash(cell) as u64 | (u64::from(hash(cell ^ 0x9e37_79b9)) << 32);
            if glyph >> bit & 1 == 1 {
                out[y * w + x] = ink;
            }
        }
    }
    out
}

pub struct Pattern {
    r: Resolution,
    fps: u32,
    background: YuvFrame,
    window: (usize, usize, Vec<u8>),
    column: (usize, usize, Vec<u8>),
}

impl Pattern {
    pub fn new(r: Resolution, fps: u32) -> Self {
        let (w, h) = (r.width as usize, r.height as usize);
        let mut bg = vec![0u8; w * h * 3 / 2];
        let text = text_tile(w, h, 1, 0, 1);
        {
            let (y, uv) = bg.split_at_mut(w * h);
            for row in 0..h {
                let base = 60 + (row * 80 / h) as u8;
                for col in 0..w {
                    // Desktop icons/text in the left third, gradient elsewhere.
                    let ink = col < w / 3 && text[row * w + col] == 1;
                    y[row * w + col] = if ink { 235 } else { base };
                }
            }
            let (u, v) = uv.split_at_mut(w * h / 4);
            for row in 0..h / 2 {
                for col in 0..w / 2 {
                    u[row * w / 2 + col] = 140 + (col * 20 / (w / 2).max(1)) as u8;
                    v[row * w / 2 + col] = 110 + (row * 20 / (h / 2).max(1)) as u8;
                }
            }
        }
        let background = YuvFrame::from_i420(r, bg).expect("even size");
        let (ww, wh) = ((w / 3) & !1, (h / 3) & !1);
        let window = (ww, wh, text_tile(ww, wh, 2, 240, 30));
        let (cw, ch) = ((w / 5) & !1, h);
        // Twice the height so the column can scroll and wrap.
        let column = (cw, ch * 2, text_tile(cw, ch * 2, 3, 250, 20));
        Self {
            r,
            fps,
            background,
            window,
            column,
        }
    }

    pub fn resolution(&self) -> Resolution {
        self.r
    }

    pub fn frame(&self, index: u32) -> YuvFrame {
        let (w, h) = (self.r.width as usize, self.r.height as usize);
        let mut f = self.background.clone();
        let fps = self.fps.max(1) as usize;
        let i = index as usize;
        let (y, u, v) = f.planes_mut();

        // A window sliding left and right, across in 2 s.
        let (ww, wh, wtext) = &self.window;
        let span = w.saturating_sub(*ww).max(1);
        let period = 2 * fps;
        let phase = i % (2 * period);
        let travel = if phase < period {
            phase
        } else {
            2 * period - phase
        };
        let wx = (travel * span / period) & !1;
        let wy = (h / 6) & !1;
        for row in 0..*wh {
            let dst = (wy + row) * w + wx;
            y[dst..dst + ww].copy_from_slice(&wtext[row * ww..row * ww + ww]);
        }
        for row in 0..wh / 2 {
            let dst = (wy / 2 + row) * (w / 2) + wx / 2;
            u[dst..dst + ww / 2].fill(128);
            v[dst..dst + ww / 2].fill(128);
        }

        // A text column on the right scrolling up at 180 px/s.
        let (cw, ch2, ctext) = &self.column;
        let ch = ch2 / 2;
        let cx = (w - cw) & !1;
        let offset = (i * 180 / fps) % ch;
        for row in 0..ch.min(h) {
            let src = (row + offset) * cw;
            let dst = row * w + cx;
            y[dst..dst + cw].copy_from_slice(&ctext[src..src + cw]);
        }
        for row in 0..h / 2 {
            let dst = row * (w / 2) + cx / 2;
            u[dst..dst + cw / 2].fill(128);
            v[dst..dst + cw / 2].fill(128);
        }

        // A "video" area bottom-left: moving pattern plus per-frame noise.
        let (vw, vh) = ((w / 3) & !1, (h / 3) & !1);
        let (vx, vy) = (0usize, (h - vh) & !1);
        let t = i as u32;
        let mut seed = hash(t.wrapping_add(0x51ed));
        for row in 0..vh {
            for col in 0..vw {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                // Smooth moving gradients, like video, with light grain.
                let a = (col as u32 + t * 6) % 256;
                let b = (row as u32 + t * 3) % 256;
                let tri = |v: u32| if v < 128 { v } else { 255 - v };
                let wave = (tri(a) + tri(b)) / 2;
                let noise = (seed & 7) as i32 - 4;
                let value = (60 + wave as i32 + noise).clamp(16, 235);
                y[(vy + row) * w + vx + col] = value as u8;
            }
        }
        for row in 0..vh / 2 {
            for col in 0..vw / 2 {
                let k = (row + col + i * 2) as u32;
                u[(vy / 2 + row) * (w / 2) + vx / 2 + col] = (96 + (k & 63)) as u8;
                v[(vy / 2 + row) * (w / 2) + vx / 2 + col] = (160 - ((k * 3) & 63)) as u8;
            }
        }
        f
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_deterministic_and_move() {
        for r in [
            Resolution::new(1920, 1080),
            Resolution::new(176, 144),
            Resolution::new(1366, 768),
        ] {
            let p = Pattern::new(r, 60);
            assert_eq!(p.frame(7), Pattern::new(r, 60).frame(7));
            assert_ne!(p.frame(7), p.frame(8));
        }
    }
}
