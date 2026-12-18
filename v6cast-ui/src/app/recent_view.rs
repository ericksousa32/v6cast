//! The Recent list in the sidebar of the home and watch screens, and the tab
//! that shows the sidebar again while a session runs.
//!
//! While this computer watches or shares, the sidebar of the home and watch
//! screens folds away (the list is nobody's business on a shared screen);
//! a tab at the main area's left edge brings it back. On the watch screen
//! the tab shows with the other controls over the picture.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

use egui::{pos2, vec2, Align2, Area, Color32, Id, Order, Rect, RichText, Sense, Stroke, Ui};

use super::{App, Screen};
use crate::i18n::Strings;
use crate::icons::{self, Icon};
use crate::recent::Entry;
use crate::theme;
use crate::watch::Outcome;

/// The height of a host's row.
const ROW_HEIGHT: f32 = 48.0;
/// The tab: half a disc on the main area's left edge.
const TAB: egui::Vec2 = vec2(22.0, 44.0);

impl App {
    /// Whether the sidebar folds away now: a session runs, on a screen
    /// whose sidebar is the Recent list.
    pub(super) fn sidebar_folds(&self) -> bool {
        (self.is_watching() || self.is_sharing()) && self.screen != Screen::Share
    }

    /// Whether the sidebar is drawn this frame. It folds again each time a
    /// session starts.
    pub(super) fn sidebar_shown(&mut self) -> bool {
        let live = self.is_watching() || self.is_sharing();
        if live && !self.was_live {
            self.sidebar_open = false;
        }
        self.was_live = live;
        !self.sidebar_folds() || self.sidebar_open
    }

    /// Brings the Recent list up to date with how connections ended.
    pub(super) fn follow_outcomes(&mut self) {
        let mut changed = false;
        for outcome in self.watch.take_outcomes() {
            changed |= match outcome {
                Outcome::Connected {
                    invite,
                    host,
                    remember,
                } => self.recents.connected(&invite, &host, unix_now(), remember),
                Outcome::Refused { token } => self.recents.refused(&token),
            };
        }
        if changed {
            self.store_recents();
        }
    }

    /// Puts the list, sealed, in the preferences (written with them).
    pub(super) fn store_recents(&mut self) {
        match self.recents.seal() {
            Ok(sealed) => self.prefs.get_mut().recent = sealed,
            Err(e) => crate::log_error("saving the recent list", &e),
        }
    }

    /// Empties the list and deletes its key.
    pub(super) fn clear_recents(&mut self) {
        self.recents.clear();
        self.store_recents();
    }

    /// The Recent list, in the sidebar.
    pub(super) fn recent_list(&mut self, ui: &mut Ui, t: &Strings) {
        if self.recents.entries().is_empty() {
            ui.label(RichText::new(t.nothing_yet).size(13.0).color(theme::MUTED));
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(RichText::new(t.recent_hint).size(12.0).color(theme::MUTED))
                    .wrap(),
            );
            return;
        }
        let now = unix_now();
        let mut open = None;
        let mut forget = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                for (i, entry) in self.recents.entries().iter().enumerate() {
                    let (clicked, forgotten) = host_row(ui, t, entry, now);
                    if clicked {
                        open = Some(i);
                    }
                    if forgotten {
                        forget = Some(i);
                    }
                }
            });
        if let Some(i) = forget {
            self.recents.forget(i);
            self.store_recents();
        } else if let Some(i) = open {
            self.watch_recent(i);
        }
    }

    /// Connects to entry `index` of the list.
    fn watch_recent(&mut self, index: usize) {
        let Some(entry) = self.recents.entries().get(index) else {
            return;
        };
        let Some(invite) = entry.invite.clone() else {
            return;
        };
        let label = entry.host.clone();
        let loudness = self.loudness();
        let echoes = self.share.echoes();
        let decoder = self.prefs.get().video_backend();
        self.screen = Screen::Watch;
        self.sidebar_open = false;
        self.watch
            .connect_saved(invite, label, loudness, echoes, decoder);
        self.controls.poke(Instant::now());
    }

    /// The tab on the left edge of `main` that shows or hides the folded
    /// sidebar.
    pub(super) fn sidebar_tab(&mut self, ctx: &egui::Context, t: &Strings, main: Rect) {
        let now = Instant::now();
        let over_picture = self.screen == Screen::Watch && self.is_watching();
        if over_picture && !self.controls.visible(now, self.bar_held) {
            return;
        }
        let at = pos2(main.left(), main.center().y - TAB.y / 2.0);
        let label = if self.sidebar_open {
            t.hide_list
        } else {
            t.show_list
        };
        let open = self.sidebar_open;
        let response = Area::new(Id::unique("sidebar_tab"))
            .order(Order::Foreground)
            .fixed_pos(at)
            .show(ctx, |ui| {
                let (rect, response) = ui.allocate_exact_size(TAB, Sense::click());
                paint_tab(ui, rect, open, response.hovered());
                response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
                response.on_hover_text(label)
            })
            .inner;
        if over_picture && response.hovered() {
            self.controls.poke(now);
        }
        if response.clicked() {
            self.sidebar_open = !self.sidebar_open;
        }
    }
}

/// A host of the list: its initial, name and when it was last watched (or
/// that its invite expired), and a button to forget it while the pointer is
/// on the row. Whether the row, then the button, was clicked.
fn host_row(ui: &mut Ui, t: &Strings, entry: &Entry, now: u64) -> (bool, bool) {
    let expired = entry.expired();
    let sense = if expired {
        Sense::hover()
    } else {
        Sense::click()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), sense);
    let host = entry.host.trim();
    let name = if host.is_empty() {
        t.unnamed_host
    } else {
        host
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, !expired, name));
    let hovered = response.hovered() || response.contains_pointer();
    if hovered {
        ui.painter().rect_filled(rect, 8.0, theme::HOVER);
    }
    let initial_at = pos2(rect.left() + 22.0, rect.center().y);
    let circle = if expired {
        theme::BORDER
    } else {
        theme::AVATAR
    };
    ui.painter().circle_filled(initial_at, 15.0, circle);
    // As the user's own avatar: `?` without a name.
    let initial: String = host
        .chars()
        .next()
        .map_or("?".into(), |c| c.to_uppercase().collect());
    ui.painter().text(
        initial_at,
        Align2::CENTER_CENTER,
        initial,
        theme::semibold(13.0),
        Color32::WHITE,
    );

    let forget_rect = Rect::from_center_size(
        pos2(rect.right() - 20.0, rect.center().y),
        egui::Vec2::splat(28.0),
    );
    let text_left = rect.left() + 46.0;
    let text_right = if hovered {
        forget_rect.left() - 4.0
    } else {
        rect.right() - 8.0
    };
    let text_rect =
        Rect::from_min_max(pos2(text_left, rect.top()), pos2(text_right, rect.bottom()));
    let when = if expired {
        t.recent_expired.to_owned()
    } else {
        ago(t, now, entry.watched)
    };
    let name_color = if expired { theme::MUTED } else { theme::TEXT };
    let mut text_ui = ui.new_child(egui::UiBuilder::new().max_rect(text_rect));
    text_ui.spacing_mut().item_spacing.y = 0.0;
    text_ui.add_space(7.0);
    text_ui.add(
        egui::Label::new(
            RichText::new(name)
                .font(theme::semibold(13.0))
                .color(name_color),
        )
        .truncate()
        .selectable(false),
    );
    text_ui.add(
        egui::Label::new(RichText::new(when).size(12.0).color(theme::MUTED))
            .truncate()
            .selectable(false),
    );

    let mut forgotten = false;
    if hovered {
        let button = ui.interact(forget_rect, response.id.with("forget"), Sense::click());
        let color = if button.hovered() {
            ui.painter().rect_filled(forget_rect, 6.0, theme::BORDER);
            theme::TEXT
        } else {
            theme::MUTED
        };
        icons::paint(ui.painter(), forget_rect, 14.0, Icon::Close, color);
        button.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, t.recent_forget));
        forgotten = button.on_hover_text(t.recent_forget).clicked();
    }
    (response.clicked() && !forgotten, forgotten)
}

/// Half a disc on the left edge, with a chevron that points where the
/// sidebar goes.
fn paint_tab(ui: &Ui, rect: Rect, open: bool, hovered: bool) {
    let painter = ui.painter().with_clip_rect(rect);
    let center = rect.left_center();
    let radius = rect.height() / 2.0;
    let fill = if hovered { theme::HOVER } else { theme::CARD };
    painter.circle_filled(center, radius, fill);
    painter.circle_stroke(center, radius - 0.5, Stroke::new(1.0, theme::BORDER));
    let c = pos2(rect.left() + rect.width() * 0.42, rect.center().y);
    let (dx, dy) = (3.0, 6.0);
    let points = if open {
        vec![c + vec2(dx, -dy), c + vec2(-dx, 0.0), c + vec2(dx, dy)]
    } else {
        vec![c + vec2(-dx, -dy), c + vec2(dx, 0.0), c + vec2(-dx, dy)]
    };
    let color = if hovered { theme::TEXT } else { theme::MUTED };
    painter.add(egui::Shape::line(points, Stroke::new(2.0, color)));
}

/// Seconds since 1970.
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// How long ago `then` was, at `now` (both in seconds since 1970).
fn ago(t: &Strings, now: u64, then: u64) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    const DAY: u64 = 24 * HOUR;
    let n = |unit: u64| (now.saturating_sub(then) / unit).to_string();
    match now.saturating_sub(then) {
        s if s < MINUTE => t.ago_now.to_owned(),
        s if s < HOUR => t.ago_minutes.replace("{n}", &n(MINUTE)),
        s if s < DAY => t.ago_hours.replace("{n}", &n(HOUR)),
        s if s < 2 * DAY => t.ago_yesterday.to_owned(),
        _ => t.ago_days.replace("{n}", &n(DAY)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Lang;

    #[test]
    fn how_long_ago_reads_in_both_languages() {
        let en = Lang::En.strings();
        let pt = Lang::Pt.strings();
        let now = 10_000_000;
        assert_eq!(ago(en, now, now - 5), "Just now");
        assert_eq!(ago(en, now, now - 5 * 60), "5 min ago");
        assert_eq!(ago(pt, now, now - 3 * 3600), "Há 3 h");
        assert_eq!(ago(en, now, now - 30 * 3600), "Yesterday");
        assert_eq!(ago(pt, now, now - 4 * 86_400), "Há 4 dias");
        assert_eq!(ago(en, now, now + 100), "Just now", "a clock set back");
    }
}
