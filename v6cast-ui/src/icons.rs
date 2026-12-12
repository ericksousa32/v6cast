//! Line icons drawn with the painter, on a 24 x 24 grid scaled to the rect.

use egui::{Color32, Painter, Pos2, Rect, Stroke};

/// The icons the interface uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Home,
    Share,
    Watch,
    Speaker,
    SpeakerMuted,
    Stats,
    Fullscreen,
    ExitFullscreen,
    Monitor,
    Window,
    Refresh,
    Settings,
    Close,
}

impl Icon {
    pub const ALL: [Icon; 13] = [
        Icon::Home,
        Icon::Share,
        Icon::Watch,
        Icon::Speaker,
        Icon::SpeakerMuted,
        Icon::Stats,
        Icon::Fullscreen,
        Icon::ExitFullscreen,
        Icon::Monitor,
        Icon::Window,
        Icon::Refresh,
        Icon::Settings,
        Icon::Close,
    ];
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
        Icon::Speaker | Icon::SpeakerMuted => {
            let body = vec![
                p(4.0, 9.0),
                p(8.0, 9.0),
                p(13.0, 5.0),
                p(13.0, 19.0),
                p(8.0, 15.0),
                p(4.0, 15.0),
            ];
            painter.add(egui::Shape::closed_line(body, stroke));
            if icon == Icon::SpeakerMuted {
                line(&[p(17.0, 9.0), p(22.0, 15.0)]);
                line(&[p(22.0, 9.0), p(17.0, 15.0)]);
            } else {
                let arc: Vec<Pos2> = (0..=12)
                    .map(|i| {
                        let a = (i as f32 / 12.0 - 0.5) * std::f32::consts::FRAC_PI_2 * 1.4;
                        p(13.0 + 4.0 * a.cos() + 0.5, 12.0 + 4.0 * a.sin())
                    })
                    .collect();
                line(&arc);
            }
        }
        Icon::Stats => {
            line(&[p(5.0, 20.0), p(5.0, 12.0)]);
            line(&[p(12.0, 20.0), p(12.0, 5.0)]);
            line(&[p(19.0, 20.0), p(19.0, 11.0)]);
        }
        Icon::Fullscreen => {
            line(&[p(4.0, 9.0), p(4.0, 4.0), p(9.0, 4.0)]);
            line(&[p(15.0, 4.0), p(20.0, 4.0), p(20.0, 9.0)]);
            line(&[p(4.0, 15.0), p(4.0, 20.0), p(9.0, 20.0)]);
            line(&[p(15.0, 20.0), p(20.0, 20.0), p(20.0, 15.0)]);
        }
        Icon::ExitFullscreen => {
            line(&[p(9.0, 4.0), p(9.0, 9.0), p(4.0, 9.0)]);
            line(&[p(15.0, 4.0), p(15.0, 9.0), p(20.0, 9.0)]);
            line(&[p(9.0, 20.0), p(9.0, 15.0), p(4.0, 15.0)]);
            line(&[p(15.0, 20.0), p(15.0, 15.0), p(20.0, 15.0)]);
        }
        Icon::Monitor => {
            screen(painter, p(3.0, 4.0), p(21.0, 16.0), stroke);
            line(&[p(8.0, 20.0), p(16.0, 20.0)]);
            line(&[p(12.0, 16.0), p(12.0, 20.0)]);
        }
        Icon::Window => {
            screen(painter, p(3.0, 5.0), p(21.0, 19.0), stroke);
            line(&[p(3.0, 9.0), p(21.0, 9.0)]);
            painter.circle_filled(p(6.0, 7.0), 0.9 * scale, color);
            painter.circle_filled(p(8.8, 7.0), 0.9 * scale, color);
        }
        Icon::Refresh => {
            let arc: Vec<Pos2> = (0..=24)
                .map(|i| {
                    let a = -0.35 + i as f32 / 24.0 * 5.2;
                    p(12.0 + 7.5 * a.cos(), 12.0 + 7.5 * a.sin())
                })
                .collect();
            let end = *arc.last().expect("the arc has points");
            line(&arc);
            line(&[
                end + egui::vec2(-4.0, -0.5) * scale,
                end,
                end + egui::vec2(0.5, -4.0) * scale,
            ]);
        }
        Icon::Settings => {
            // A gear: eight teeth around a ring, and the hole in the middle.
            const TEETH: usize = 8;
            let ring: Vec<Pos2> = (0..TEETH)
                .flat_map(|k| {
                    let a = k as f32 / TEETH as f32 * std::f32::consts::TAU;
                    [(7.2, -0.32), (9.8, -0.17), (9.8, 0.17), (7.2, 0.32)]
                        .map(|(r, da)| p(12.0 + r * (a + da).cos(), 12.0 + r * (a + da).sin()))
                })
                .collect();
            painter.add(egui::Shape::closed_line(ring, stroke));
            painter.circle_stroke(p(12.0, 12.0), 3.0 * scale, stroke);
        }
        Icon::Close => {
            line(&[p(6.0, 6.0), p(18.0, 18.0)]);
            line(&[p(18.0, 6.0), p(6.0, 18.0)]);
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
        for icon in Icon::ALL {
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
