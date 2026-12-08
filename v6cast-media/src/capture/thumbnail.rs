//! Small still pictures of the monitors and windows, for a list to show.
//!
//! On Windows a monitor is copied from the screen and a window is asked to
//! draw itself (`PrintWindow`), both shrunk with GDI. Neither is a capture
//! session, so Windows draws no yellow border for them. A minimized window
//! has nothing to show, and a picture that comes back all black (protected
//! content, some games) is dropped: the list then keeps its drawing.
//!
//! The pictures can show personal details: they stay in memory and are
//! never logged or written anywhere.

use std::fmt;

use super::{CaptureError, SourceEntry};
use crate::scale::Resolution;

/// A small picture of a source: RGBA, rows top to bottom, no padding.
#[derive(Clone, PartialEq, Eq)]
pub struct Thumbnail {
    pub size: Resolution,
    pub rgba: Vec<u8>,
}

impl fmt::Debug for Thumbnail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Thumbnail({}x{})", self.size.width, self.size.height)
    }
}

/// A picture of `entry` that fits in `max`, keeping its shape. `None` when
/// there is nothing to show (a minimized window, an all-black picture).
/// Windows only; elsewhere [`CaptureError::Unsupported`].
pub fn thumbnail(entry: &SourceEntry, max: Resolution) -> Result<Option<Thumbnail>, CaptureError> {
    #[cfg(windows)]
    {
        super::win::thumbnail(entry, max)
    }
    #[cfg(not(windows))]
    {
        let _ = (entry, max);
        Err(CaptureError::Unsupported)
    }
}

/// The size `source` takes inside `max`, its shape kept and never larger
/// than it is.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn fit(source: Resolution, max: Resolution) -> Resolution {
    if source.width == 0 || source.height == 0 {
        return Resolution::new(1, 1);
    }
    let scale = (f64::from(max.width) / f64::from(source.width))
        .min(f64::from(max.height) / f64::from(source.height))
        .min(1.0);
    let side = |n: u32| ((f64::from(n) * scale).round() as u32).max(1);
    Resolution::new(side(source.width), side(source.height))
}

/// A rectangle in screen pixels, edges as Windows gives them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Edges {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Where the visible window (`frame`, without the invisible resize borders)
/// lies in the picture `PrintWindow` draws of the whole `window`: its
/// offset and size, or `None` when nothing of it shows.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn visible_part(window: Edges, frame: Edges) -> Option<(i32, i32, i32, i32)> {
    let left = frame.left.max(window.left);
    let top = frame.top.max(window.top);
    let right = frame.right.min(window.right);
    let bottom = frame.bottom.min(window.bottom);
    (right > left && bottom > top).then(|| {
        (
            left - window.left,
            top - window.top,
            right - left,
            bottom - top,
        )
    })
}

/// Takes GDI's BGRX pixels as an RGBA picture, or `None` when every pixel
/// is (nearly) black: what a window that cannot be drawn this way gives.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn from_bgrx(mut pixels: Vec<u8>, size: Resolution) -> Option<Thumbnail> {
    const DARK: u8 = 4;
    let expected = size.area() as usize * 4;
    if pixels.len() != expected || expected == 0 {
        return None;
    }
    let blank = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .all(|p| p[0] <= DARK && p[1] <= DARK && p[2] <= DARK);
    if blank {
        return None;
    }
    for p in pixels.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
        // GDI leaves the fourth byte at zero.
        p[3] = u8::MAX;
    }
    Some(Thumbnail { size, rgba: pixels })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_keeps_its_shape_inside_the_box() {
        let max = Resolution::new(112, 68);
        assert_eq!(
            fit(Resolution::new(2560, 1440), max),
            Resolution::new(112, 63)
        );
        assert_eq!(
            fit(Resolution::new(800, 1200), max),
            Resolution::new(45, 68)
        );
        assert_eq!(
            fit(Resolution::new(50, 20), max),
            Resolution::new(50, 20),
            "never larger"
        );
        assert_eq!(
            fit(Resolution::new(10_000, 1), max),
            Resolution::new(112, 1)
        );
        assert_eq!(fit(Resolution::new(0, 0), max), Resolution::new(1, 1));
    }

    #[test]
    fn the_invisible_borders_are_cut_off() {
        let window = Edges {
            left: 92,
            top: 100,
            right: 908,
            bottom: 708,
        };
        let frame = Edges {
            left: 100,
            top: 100,
            right: 900,
            bottom: 700,
        };
        assert_eq!(visible_part(window, frame), Some((8, 0, 800, 600)));
        assert_eq!(visible_part(window, window), Some((0, 0, 816, 608)));
        let elsewhere = Edges {
            left: 2000,
            top: 0,
            right: 2100,
            bottom: 50,
        };
        assert_eq!(visible_part(window, elsewhere), None);
    }

    #[test]
    fn pixels_turn_to_rgba_and_black_ones_are_dropped() {
        let size = Resolution::new(2, 1);
        let picture = from_bgrx(vec![10, 20, 30, 0, 1, 2, 3, 0], size).unwrap();
        assert_eq!(picture.rgba, vec![30, 20, 10, 255, 3, 2, 1, 255]);
        assert_eq!(
            from_bgrx(vec![0, 0, 0, 0, 4, 4, 4, 0], size),
            None,
            "all black"
        );
        assert_eq!(from_bgrx(vec![1, 2, 3, 0], size), None, "short");
        assert_eq!(format!("{picture:?}"), "Thumbnail(2x1)");
    }
}
