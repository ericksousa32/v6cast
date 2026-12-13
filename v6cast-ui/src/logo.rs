//! The v6cast mark: a V and a slanted I next to it ("VI", six), in the
//! application's colours, for the badge at the top of the rail.
//!
//! `assets/icon/generate.py` draws the same mark for the window and the
//! executables; the numbers here are its `GLYPH` and must stay the same.
//! The badge is drawn with the painter rather than from a picture, so it is
//! sharp at any display scale.

use egui::epaint::{Mesh, RectShape, TessellationOptions, Tessellator, Vertex, WHITE_UV};
use egui::{pos2, vec2, Color32, Painter, Pos2, Rect, Shape, Stroke, StrokeKind};

use crate::theme;

/// The badge's gradient, top to bottom.
const BACKGROUND: [Color32; 2] = [
    Color32::from_rgb(0x22, 0x25, 0x2a),
    Color32::from_rgb(0x16, 0x17, 0x1a),
];
/// The mark's gradient, bottom left to top right: the accent blue to a
/// lighter blue.
const MARK: [Color32; 2] = [theme::ACCENT, Color32::from_rgb(0x8f, 0xb0, 0xff)];

// The mark, in glyph units (y down, top 0, baseline H): the slant and width
// of the V's left arm, the slant of the two slashes, the gap between the V's
// right arm and the I, the beak at the top left, and the share of the badge's
// width the mark takes.
const H: f32 = 520.0;
const S1: f32 = 0.10;
const T: f32 = 132.0;
const S2: f32 = 0.58;
const GAP: f32 = 72.0;
const BEAK: f32 = 100.0;
const DROP: f32 = 74.0;
const WIDTH: f32 = 0.66;

/// The three strokes of the mark fitted into `rect` (a square), each a
/// simple polygon whose first corner sees all the others.
pub fn strokes(rect: Rect) -> [Vec<Pos2>; 3] {
    // The slashes are as wide as the left arm across their slant.
    let t2 = (T * (1.0 + S2 * S2).sqrt() / (1.0 + S1 * S1).sqrt()).round();
    let left = [
        (T, 0.0),
        (T + S1 * H, H),
        (S1 * H, H),
        (S1 * DROP, DROP),
        (-BEAK, 0.0),
    ];
    let b0 = S1 * H + 0.30 * T;
    let right = [
        (b0, H),
        (b0 + t2, H),
        (b0 + t2 + S2 * H, 0.0),
        (b0 + S2 * H, 0.0),
    ];
    let i0 = b0 + t2 + GAP;
    let slash = [
        (i0, H),
        (i0 + t2, H),
        (i0 + t2 + S2 * H, 0.0),
        (i0 + S2 * H, 0.0),
    ];
    let (x0, x1) = (-BEAK, i0 + t2 + S2 * H);
    let size = rect.width();
    let k = size * WIDTH / (x1 - x0);
    // Optical centre: a touch to the left, as the slashes lean right.
    let ox = rect.left() + (size - (x1 - x0) * k) / 2.0 - x0 * k - size * 0.01;
    let oy = rect.top() + (rect.height() - H * k) / 2.0;
    let place = |points: &[(f32, f32)]| -> Vec<Pos2> {
        points
            .iter()
            .map(|&(x, y)| pos2(ox + x * k, oy + y * k))
            .collect()
    };
    [place(&left), place(&right), place(&slash)]
}

/// Paints the badge into `rect` (a square): the rail's rounding, a dark
/// gradient with a thin border, and the mark in blue.
pub fn paint_badge(painter: &Painter, rect: Rect) {
    let ppp = painter.pixels_per_point();
    let radius = rect.width() / 3.0;

    let mut background = Mesh::default();
    Tessellator::new(ppp, TessellationOptions::default(), [1, 1], Vec::new()).tessellate_rect(
        &RectShape::filled(rect, radius, Color32::WHITE),
        &mut background,
    );
    for v in &mut background.vertices {
        let t = (v.pos.y - rect.top()) / rect.height();
        v.color = shade(BACKGROUND, t, v.color);
    }
    painter.add(Shape::mesh(background));
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, theme::BORDER),
        StrokeKind::Inside,
    );

    // The mark's gradient runs along this line, as in the SVG.
    let from = rect.min + vec2(0.20, 0.72) * rect.size();
    let to = rect.min + vec2(0.82, 0.28) * rect.size();
    let along = to - from;
    let mut mark = Mesh::default();
    for stroke in strokes(rect) {
        fill_polygon(&mut mark, &stroke, 1.0 / ppp, |p| {
            let t = (p - from).dot(along) / along.length_sq();
            shade(MARK, t, Color32::WHITE)
        });
    }
    painter.add(Shape::mesh(mark));
}

/// The colour `t` of the way along `gradient` (in gamma space, as SVG
/// does), with the coverage of `coverage` (a tessellated white).
fn shade(gradient: [Color32; 2], t: f32, coverage: Color32) -> Color32 {
    let colour = gradient[0].lerp_to_gamma(gradient[1], t.clamp(0.0, 1.0));
    colour.gamma_multiply(f32::from(coverage.a()) / 255.0)
}

/// Fills a simple polygon with an anti-aliased edge `feather` wide. The
/// polygon need not be convex, but its first corner must see all the others
/// (the inside is a fan from it).
fn fill_polygon(mesh: &mut Mesh, points: &[Pos2], feather: f32, colour: impl Fn(Pos2) -> Color32) {
    let n = points.len();
    let twice_area: f32 = (0..n)
        .map(|i| {
            let (a, b) = (points[i], points[(i + 1) % n]);
            a.x * b.y - b.x * a.y
        })
        .sum();
    let outwards = if twice_area > 0.0 { 1.0 } else { -1.0 };
    let normal = |i: usize| {
        let d = (points[(i + 1) % n] - points[i]).normalized();
        vec2(d.y, -d.x) * outwards
    };
    let base = mesh.vertices.len() as u32;
    for (i, &corner) in points.iter().enumerate() {
        // The mitred normal at the corner: its length is 1 / cos of half
        // the turn, so the edge stays `feather` wide along both sides.
        let mut miter = (normal((i + n - 1) % n) + normal(i)) * 0.5;
        if miter.length_sq() > 1e-6 {
            miter /= miter.length_sq();
        }
        let inner = corner - miter * (feather * 0.5);
        let outer = corner + miter * (feather * 0.5);
        mesh.vertices.push(Vertex {
            pos: inner,
            uv: WHITE_UV,
            color: colour(inner),
        });
        mesh.vertices.push(Vertex {
            pos: outer,
            uv: WHITE_UV,
            color: Color32::TRANSPARENT,
        });
    }
    let n = n as u32;
    for i in 1..n - 1 {
        mesh.add_triangle(base, base + 2 * i, base + 2 * (i + 1));
    }
    for i in 0..n {
        let j = (i + 1) % n;
        let (inner_i, outer_i) = (base + 2 * i, base + 2 * i + 1);
        let (inner_j, outer_j) = (base + 2 * j, base + 2 * j + 1);
        mesh.add_triangle(inner_i, outer_i, outer_j);
        mesh.add_triangle(inner_i, outer_j, inner_j);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn badge() -> Rect {
        Rect::from_min_size(pos2(10.0, 20.0), vec2(48.0, 48.0))
    }

    #[test]
    fn the_mark_sits_inside_the_badge_with_room_around_it() {
        let rect = badge();
        let all: Vec<Pos2> = strokes(rect).into_iter().flatten().collect();
        let bounds = Rect::from_points(&all);
        assert!((bounds.width() - 48.0 * WIDTH).abs() < 0.01, "{bounds:?}");
        // Centred up and down, and a touch left of centre across.
        assert!((bounds.center().y - rect.center().y).abs() < 0.01);
        let shift = bounds.center().x - rect.center().x;
        assert!((-1.0..0.0).contains(&shift), "{shift}");
        assert!(rect.shrink(4.0).contains_rect(bounds));
    }

    #[test]
    fn the_v_meets_at_the_bottom_and_the_i_stands_apart() {
        let [left, right, slash] = strokes(badge());
        let right_of = |p: &[Pos2]| p.iter().map(|q| q.x).fold(f32::MIN, f32::max);
        let left_of = |p: &[Pos2]| p.iter().map(|q| q.x).fold(f32::MAX, f32::min);
        let bottom = |p: &[Pos2]| p.iter().map(|q| q.y).fold(f32::MIN, f32::max);
        // The V's arms overlap at the bottom; the I starts after a gap.
        assert!(left_of(&right) < right_of(&left));
        let foot = |p: &[Pos2]| {
            p.iter()
                .filter(|q| (q.y - bottom(p)).abs() < 0.01)
                .map(|q| q.x)
                .fold(f32::MIN, f32::max)
        };
        assert!(left_of(&slash) > foot(&right) + 1.5);
        assert_eq!(bottom(&left), bottom(&slash));
    }

    #[test]
    fn a_filled_polygon_has_its_inside_and_a_feathered_edge() {
        let square = [
            pos2(0.0, 0.0),
            pos2(10.0, 0.0),
            pos2(10.0, 10.0),
            pos2(0.0, 10.0),
        ];
        for points in [square.to_vec(), square.iter().rev().copied().collect()] {
            let mut mesh = Mesh::default();
            fill_polygon(&mut mesh, &points, 1.0, |_| Color32::WHITE);
            assert_eq!(mesh.vertices.len(), 8);
            // Two triangles inside, two for each of the four edges.
            assert_eq!(mesh.indices.len(), 3 * (2 + 8));
            // The opaque ring is inside the square, the clear one outside,
            // whichever way round the corners go.
            for pair in mesh.vertices.chunks(2) {
                let (inner, outer) = (pair[0], pair[1]);
                assert_eq!(inner.color, Color32::WHITE);
                assert_eq!(outer.color, Color32::TRANSPARENT);
                let centre = pos2(5.0, 5.0);
                assert!(inner.pos.distance(centre) < outer.pos.distance(centre));
            }
        }
    }

    #[test]
    fn the_gradient_keeps_the_coverage() {
        let half = Color32::from_rgba_premultiplied(128, 128, 128, 128);
        let c = shade(MARK, 0.0, half);
        assert_eq!(c.a(), 128);
        assert!(c.r() <= 128 && c.g() <= 128 && c.b() <= 128);
        assert_eq!(shade(MARK, -1.0, Color32::WHITE), MARK[0]);
        assert_eq!(shade(MARK, 2.0, Color32::WHITE), MARK[1]);
    }
}
