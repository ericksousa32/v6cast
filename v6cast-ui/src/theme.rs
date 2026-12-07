//! Colours, sizes and the egui style of the interface: dark, with a navigation
//! rail on the left, a sidebar and the main area.

use std::sync::Arc;

use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Stroke, TextStyle,
};

/// Navigation rail, the darkest band on the left.
pub const RAIL: Color32 = Color32::from_rgb(0x16, 0x17, 0x1a);
/// Sidebar next to the rail.
pub const SIDEBAR: Color32 = Color32::from_rgb(0x1d, 0x1f, 0x23);
/// The user's panel at the bottom of the sidebar.
pub const USER_PANEL: Color32 = Color32::from_rgb(0x19, 0x1a, 0x1e);
/// Main area.
pub const MAIN: Color32 = Color32::from_rgb(0x26, 0x28, 0x2d);
/// Cards and raised boxes in the main area.
pub const CARD: Color32 = Color32::from_rgb(0x2f, 0x32, 0x38);
/// A rail button at rest.
pub const RAIL_BUTTON: Color32 = Color32::from_rgb(0x26, 0x28, 0x2d);
/// A button or row under the pointer.
/// The viewers and activity panel while sharing.
pub const PANEL: Color32 = Color32::from_rgb(0x2b, 0x2d, 0x31);
pub const HOVER: Color32 = Color32::from_rgb(0x34, 0x37, 0x3e);
pub const BORDER: Color32 = Color32::from_rgb(0x3a, 0x3d, 0x44);
pub const TEXT: Color32 = Color32::from_rgb(0xe9, 0xea, 0xee);
/// Secondary text: 6:1 on the main area, 7:1 on the sidebar.
pub const MUTED: Color32 = Color32::from_rgb(0xa3, 0xa7, 0xb0);
/// The selected item and the main action; white text on it reads at 4.9:1.
pub const ACCENT: Color32 = Color32::from_rgb(0x35, 0x63, 0xe9);
/// The "watch" action.
pub const GREEN: Color32 = Color32::from_rgb(0x1f, 0x7a, 0x4d);
/// Status dot while watching or sharing.
pub const LIVE: Color32 = Color32::from_rgb(0x2f, 0xbf, 0x71);
/// Status dot when idle.
pub const IDLE_DOT: Color32 = Color32::from_rgb(0x80, 0x84, 0x8e);
/// The user's avatar.
pub const AVATAR: Color32 = Color32::from_rgb(0xc2, 0x57, 0x1a);

pub const RAIL_WIDTH: f32 = 72.0;
pub const SIDEBAR_WIDTH: f32 = 260.0;
/// Height of the title bars of the sidebar and the main area.
pub const HEADER_HEIGHT: f32 = 56.0;

/// The family of the semibold weight, for titles and names.
pub const SEMIBOLD: &str = "semibold";

/// Text in the semibold weight, `size` points.
pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(SEMIBOLD.into()))
}

/// Inter (regular and semibold) first, egui's own fonts as fallbacks for the
/// characters Inter lacks; Hack stays the monospace font.
pub fn fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    for (name, data) in [
        (
            "inter",
            &include_bytes!("../assets/fonts/Inter-Regular.ttf")[..],
        ),
        (
            "inter-semibold",
            &include_bytes!("../assets/fonts/Inter-SemiBold.ttf")[..],
        ),
    ] {
        fonts
            .font_data
            .insert(name.into(), Arc::new(FontData::from_static(data)));
    }
    let fallbacks = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    let with = |first: &str| {
        let mut list = vec![first.to_string()];
        list.extend(fallbacks.iter().cloned());
        list
    };
    fonts
        .families
        .insert(FontFamily::Proportional, with("inter"));
    fonts
        .families
        .insert(FontFamily::Name(SEMIBOLD.into()), with("inter-semibold"));
    fonts
}

/// Sets the fonts and the dark style on `ctx`.
pub fn apply(ctx: &egui::Context) {
    ctx.set_fonts(fonts());
    ctx.set_visuals(egui::Visuals::dark());
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Small, FontId::proportional(12.0)),
            (TextStyle::Body, FontId::proportional(14.0)),
            (TextStyle::Button, FontId::proportional(14.0)),
            (TextStyle::Heading, FontId::proportional(28.0)),
            (TextStyle::Monospace, FontId::monospace(13.0)),
        ]
        .into();
        let v = &mut style.visuals;
        v.override_text_color = Some(TEXT);
        v.panel_fill = MAIN;
        v.window_fill = CARD;
        v.extreme_bg_color = SIDEBAR;
        v.selection.bg_fill = ACCENT;
        v.hyperlink_color = Color32::from_rgb(0x8f, 0xb0, 0xff);
        for w in [
            &mut v.widgets.inactive,
            &mut v.widgets.hovered,
            &mut v.widgets.active,
        ] {
            w.corner_radius = CornerRadius::same(8);
        }
        v.widgets.inactive.weak_bg_fill = BORDER;
        v.widgets.hovered.weak_bg_fill = HOVER;
        v.widgets.hovered.bg_stroke = Stroke::NONE;
    });
}
