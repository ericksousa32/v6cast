//! Line icons drawn with the painter, on a 24 x 24 grid scaled to the rect.

use egui::{Color32, Painter, Pos2, Rect, Stroke};

/// The icons the interface uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Home,
    Share,
    Watch,
}

/// Draws `icon` centred in `rect`, `size` points wide.
pub fn paint(painter: &Painter, rect: Rect, size: f32, icon: Icon, color: Color32) {
    let scale = size / 24.0;
    let origin = rect.center() - egui::vec2(size, size) / 2.0;
    let p = |x: f32, y: f32| -> Pos2 { origin + egui::vec2(x, y) * scale };
    let stroke = Stroke::new(1.8 * scale.max(0.75), color);
    let line = |points: &[Pos2]| painter.line(points.to_vec(), stroke);
    match icon {
        Icon::Home => {
            line(&[p(3.0, 10.5), p(12.0, 3.0), p(21.0, 10.5)]);
            line(&[p(5.0, 9.5), p(5.0, 20.0), p(19.0, 20.0), p(19.0, 9.5)]);
        }
        Icon::Share => {
            screen(painter, p(3.0, 4.0), p(21.0, 16.0), stroke);
            line(&[p(8.0, 20.0), p(16.0, 20.0)]);
            line(&[p(12.0, 16.0), p(12.0, 20.0)]);
            line(&[p(12.0, 13.0), p(12.0, 7.0)]);
            line(&[p(9.5, 9.5), p(12.0, 7.0), p(14.5, 9.5)]);
        }
        Icon::Watch => {
            let eye: Vec<Pos2> = (0..=32)
                .map(|i| {
                    let t = i as f32 / 32.0 * std::f32::consts::TAU;
                    p(
                        12.0 + 10.0 * t.cos(),
                        12.0 + 7.0 * t.sin() * (1.0 - 0.25 * t.cos().abs()),
                    )
                })
                .collect();
            painter.add(egui::Shape::closed_line(eye, stroke));
            painter.circle_stroke(p(12.0, 12.0), 3.0 * scale, stroke);
        }
    }
}

/// A screen outline with rounded corners, from `min` to `max`.
fn screen(painter: &Painter, min: Pos2, max: Pos2, stroke: Stroke) {
    painter.rect_stroke(
        Rect::from_min_max(min, max),
        2.0,
        stroke,
        egui::StrokeKind::Middle,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::pos2;

    #[test]
    fn every_icon_draws_something() {
        for icon in [Icon::Home, Icon::Share, Icon::Watch] {
            let ctx = egui::Context::default();
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                let rect = Rect::from_min_size(pos2(10.0, 10.0), egui::vec2(48.0, 48.0));
                paint(ui.painter(), rect, 22.0, icon, Color32::WHITE);
            });
            out.textures_delta.clear();
            assert!(!out.shapes.is_empty(), "{icon:?} drew nothing");
        }
    }
}
