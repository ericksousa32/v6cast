//! The settings panel: opened with the gear under the sidebar, it covers the
//! window like a dialog, with its sections on the left and the chosen one on
//! the right. One section for now, System: hardware acceleration, and the
//! Recent list's invites.
//!
//! What it changes is saved at once, as every other choice. The video
//! backend is read when a share or a connection starts, so a session that
//! runs keeps the one it started with.

use egui::{
    pos2, vec2, Align2, Color32, Context, CornerRadius, Frame, Id, Margin, Rect, RichText, Sense,
    Stroke, Ui, UiBuilder,
};

use super::App;
use crate::i18n::Strings;
use crate::icons::{self, Icon};
use crate::theme;

/// Space between the panel and the window's edges.
const OUTSIDE: f32 = 40.0;
/// The panel stops growing at this size on a large window.
const LARGEST: egui::Vec2 = vec2(980.0, 680.0);
/// Width of the sections' column.
const NAV_WIDTH: f32 = 220.0;
/// Width of the content: a setting's text does not run wider.
const CONTENT_WIDTH: f32 = 620.0;
/// The on/off switch.
const SWITCH: egui::Vec2 = vec2(40.0, 24.0);
/// The switch's track when off.
const SWITCH_OFF: Color32 = Color32::from_rgb(0x4e, 0x52, 0x5a);

impl App {
    /// Shows the settings panel.
    pub fn open_settings(&mut self) {
        self.settings_open = true;
    }

    pub fn settings_open(&self) -> bool {
        self.settings_open
    }

    /// Draws the panel when it is open, and closes it on the close button,
    /// `Esc` or a click outside it.
    pub(super) fn settings_panel(&mut self, ctx: &Context, t: &Strings) {
        if !self.settings_open {
            return;
        }
        let size = (ctx.content_rect().size() - egui::Vec2::splat(2.0 * OUTSIDE)).min(LARGEST);
        let modal = egui::Modal::new(Id::unique("settings"))
            .backdrop_color(Color32::from_black_alpha(160))
            .frame(
                Frame::NONE
                    .fill(theme::MAIN)
                    .stroke(Stroke::new(1.0, theme::BORDER))
                    .corner_radius(CornerRadius::same(12)),
            )
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                let nav = Rect::from_min_size(rect.min, vec2(NAV_WIDTH, rect.height()));
                let content = Rect::from_min_max(pos2(nav.right(), rect.top()), rect.max);
                ui.painter().rect_filled(
                    nav,
                    CornerRadius {
                        nw: 12,
                        sw: 12,
                        ne: 0,
                        se: 0,
                    },
                    theme::SIDEBAR,
                );
                ui.scope_builder(
                    UiBuilder::new().max_rect(nav.shrink2(vec2(12.0, 20.0))),
                    |ui| settings_nav(ui, t),
                );
                ui.scope_builder(UiBuilder::new().max_rect(content), |ui| {
                    self.system_section(ui, t)
                })
                .inner
            });
        if modal.inner || modal.should_close() {
            self.settings_open = false;
        }
    }

    /// The System section. True when its close button was clicked.
    fn system_section(&mut self, ui: &mut Ui, t: &Strings) -> bool {
        let close = section_header(ui, t.settings_system, t.close);
        Frame::NONE
            .inner_margin(Margin::symmetric(40, 28))
            .show(ui, |ui| {
                ui.set_max_width(CONTENT_WIDTH);
                ui.label(RichText::new(t.settings_general).font(theme::semibold(20.0)));
                ui.add_space(18.0);
                let mut on = self.prefs.get().hardware_acceleration;
                if switch_row(
                    ui,
                    t.hardware_acceleration,
                    t.hardware_acceleration_sub,
                    &mut on,
                )
                .changed()
                {
                    self.prefs.get_mut().hardware_acceleration = on;
                }
                ui.add_space(28.0);
                self.recent_setting(ui, t);
            });
        close
    }

    /// What the Recent list keeps, and the button that empties it.
    fn recent_setting(&mut self, ui: &mut Ui, t: &Strings) {
        ui.spacing_mut().item_spacing.y = 4.0;
        ui.label(RichText::new(t.settings_recent).font(theme::semibold(15.0)));
        ui.add(
            egui::Label::new(
                RichText::new(t.settings_recent_sub)
                    .size(13.0)
                    .color(theme::MUTED),
            )
            .wrap(),
        );
        ui.add_space(8.0);
        let any = !self.recents.entries().is_empty();
        let clear = ui.add_enabled(
            any,
            egui::Button::new(RichText::new(t.clear_recent).size(13.0))
                .fill(theme::BORDER)
                .corner_radius(CornerRadius::same(8))
                .min_size(vec2(0.0, 32.0)),
        );
        if clear.clicked() {
            self.clear_recents();
        }
    }
}

/// The sections' column: the panel's title and its one section, selected.
fn settings_nav(ui: &mut Ui, t: &Strings) {
    ui.label(
        RichText::new(t.settings)
            .font(theme::semibold(12.0))
            .color(theme::MUTED),
    );
    ui.add_space(8.0);
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::hover());
    ui.painter().rect_filled(rect, 8.0, theme::HOVER);
    let icon = Rect::from_center_size(
        pos2(rect.left() + 20.0, rect.center().y),
        egui::Vec2::splat(20.0),
    );
    icons::paint(ui.painter(), icon, 18.0, Icon::Monitor, theme::TEXT);
    ui.painter().text(
        pos2(rect.left() + 40.0, rect.center().y),
        Align2::LEFT_CENTER,
        t.settings_system,
        theme::semibold(14.0),
        theme::TEXT,
    );
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, true, t.settings_system));
}

/// The section's title bar, with the close button at its right. True when
/// that button was clicked.
fn section_header(ui: &mut Ui, title: &str, close: &str) -> bool {
    let (bar, _) = ui.allocate_exact_size(
        vec2(ui.available_width(), theme::HEADER_HEIGHT),
        Sense::hover(),
    );
    ui.painter().text(
        bar.left_center() + vec2(24.0, 0.0),
        Align2::LEFT_CENTER,
        title,
        theme::semibold(15.0),
        theme::TEXT,
    );
    ui.painter().hline(
        bar.x_range(),
        bar.bottom() - 0.5,
        Stroke::new(1.0, theme::SIDEBAR),
    );
    let button = Rect::from_center_size(
        pos2(bar.right() - 32.0, bar.center().y),
        egui::Vec2::splat(32.0),
    );
    icon_button(ui, button, Icon::Close, close).clicked()
}

/// A square icon button at `rect`, with `label` as its tooltip.
pub(super) fn icon_button(ui: &mut Ui, rect: Rect, icon: Icon, label: &str) -> egui::Response {
    let response = ui.interact(rect, ui.scope_id().with(label), Sense::click());
    let color = if response.hovered() {
        ui.painter().rect_filled(rect, 8.0, theme::HOVER);
        theme::TEXT
    } else {
        theme::MUTED
    };
    icons::paint(ui.painter(), rect, 18.0, icon, color);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
    response.on_hover_text(label)
}

/// A setting that is on or off: its name and what it does on the left, the
/// switch on the right, level with the name.
fn switch_row(ui: &mut Ui, title: &str, sub: &str, on: &mut bool) -> egui::Response {
    let gap = 24.0;
    let text_width = (ui.available_width() - SWITCH.x - gap).max(160.0);
    ui.horizontal_top(|ui| {
        ui.vertical(|ui| {
            ui.set_width(text_width);
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.label(RichText::new(title).font(theme::semibold(15.0)));
            ui.add(egui::Label::new(RichText::new(sub).size(13.0).color(theme::MUTED)).wrap());
        });
        ui.add_space(gap);
        switch(ui, on, title)
    })
    .inner
}

/// An on/off switch. Its response is changed when a click flipped `on`.
fn switch(ui: &mut Ui, on: &mut bool, label: &str) -> egui::Response {
    let (rect, mut response) = ui.allocate_exact_size(SWITCH, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Switch, true, *on, label));
    let how_on = ui.ctx().animate_bool_responsive(response.id, *on);
    let mut track = SWITCH_OFF.lerp_to_gamma(theme::ACCENT, how_on);
    if response.hovered() {
        track = track.gamma_multiply(1.12);
    }
    let radius = rect.height() / 2.0;
    ui.painter().rect_filled(rect, radius, track);
    let knob_x = egui::lerp((rect.left() + radius)..=(rect.right() - radius), how_on);
    ui.painter()
        .circle_filled(pos2(knob_x, rect.center().y), radius - 3.0, Color32::WHITE);
    response
}
