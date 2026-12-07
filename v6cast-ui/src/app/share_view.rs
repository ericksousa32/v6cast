//! The share screen's drawing: what to share in the sidebar, the settings
//! and the invite before the start, and the preview, the invite, the
//! figures, the viewers and the activity while sharing.

use std::time::{Duration, Instant};

use egui::{
    vec2, Align, Align2, Color32, CornerRadius, FontId, Frame, Layout, Margin, RichText,
    ScrollArea, Sense, Stroke, Ui,
};
use v6cast_media::audio::{AudioPlan, SilentReason};
use v6cast_media::capture::{CaptureSource, SourceEntry};
use v6cast_media::{Backend, Resolution};
use v6cast_protocol::{FrameRate, Preset};
use v6cast_runtime::LeaveReason;

use super::watch_view::{field_label, message_box, primary_button, secondary_button, LEAVE, LINK};
use super::{header, App, Screen};
use crate::i18n::Strings;
use crate::icons::{self, Icon};
use crate::invite::DEFAULT_PORT;
use crate::prefs::{AudioChoice, TokenMode};
use crate::share::{Choice, Happened, Phase, Plan, ShareFigures, ShareNotice, Sharing, Sources};
use crate::theme;
use crate::token::Secret;
use crate::video::{self, Layer};

/// The widest the share screen's column gets.
const COLUMN: f32 = 680.0;
/// How long "Copied" shows after a copy.
const COPIED_FOR: Duration = Duration::from_secs(2);
/// How often the figures are drawn again while sharing.
pub(super) const FIGURES_EVERY: Duration = Duration::from_millis(500);
/// Whether the audio of the shared window's application alone can be
/// sent: on Linux a window is not tied to its application, so only the
/// whole system's audio is offered.
const APP_AUDIO: bool = !cfg!(target_os = "linux");

/// The audio choice as offered here: a saved "window's app" is the whole
/// system's where that is not offered.
fn offered_audio(choice: AudioChoice) -> AudioChoice {
    match choice {
        AudioChoice::App if !APP_AUDIO => AudioChoice::System,
        c => c,
    }
}

/// The tallest the preview gets, so the invite shows without scrolling.
const PREVIEW_HEIGHT: f32 = 300.0;
/// Width of the labels left of the settings.
const LABEL_WIDTH: f32 = 150.0;
const WARN_FILL: Color32 = Color32::from_rgb(0x3a, 0x32, 0x1d);
const WARN_BORDER: Color32 = Color32::from_rgb(0x7a, 0x63, 0x2a);

impl App {
    /// The share screen in the main area.
    pub(super) fn share_screen(&mut self, ui: &mut Ui, t: &Strings) {
        self.share.address.refresh(Instant::now());
        if self.share.sharing().is_some() {
            self.sharing_view(ui, t);
        } else {
            header(ui, t.share);
            column(ui, |ui| self.share_setup(ui, t));
        }
    }

    /// The sources in the sidebar.
    pub(super) fn share_sources(&mut self, ui: &mut Ui, t: &Strings) {
        if self.share.sources.is_none() {
            self.share.load_sources();
        }
        let locked = !matches!(self.share.phase, Phase::Setup);
        let mut picked = None;
        let mut reload = false;
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                match self.share.sources.as_ref() {
                    None => {}
                    Some(Sources::Dialog) => {
                        for (kind, icon, label) in [
                            (CaptureSource::Monitor, Icon::Monitor, t.monitor),
                            (CaptureSource::Window, Icon::Window, t.window),
                        ] {
                            let selected = self.share.choice.kind == kind;
                            if source_row(ui, icon, label, None, selected, !locked).clicked() {
                                picked = Some(Choice { kind, id: None });
                            }
                        }
                        ui.add_space(10.0);
                        ui.label(RichText::new(t.dialog_note).size(12.0).color(theme::MUTED));
                    }
                    Some(Sources::Listed(list)) => {
                        let choice = self.share.choice;
                        for (kind, title) in [
                            (CaptureSource::Monitor, t.monitors),
                            (CaptureSource::Window, t.windows),
                        ] {
                            let entries: Vec<&SourceEntry> =
                                list.iter().filter(|e| e.kind == kind).collect();
                            if entries.is_empty() {
                                continue;
                            }
                            ui.add_space(6.0);
                            field_label(ui, title);
                            for entry in entries {
                                let (icon, sub) = entry_text(t, entry);
                                let response = source_row(
                                    ui,
                                    icon,
                                    &entry.name,
                                    sub.as_deref(),
                                    choice.is(entry),
                                    !locked,
                                );
                                if response.clicked() {
                                    picked = Some(Choice {
                                        kind: entry.kind,
                                        id: Some(entry.id),
                                    });
                                }
                            }
                        }
                        ui.add_space(10.0);
                        reload = refresh_button(ui, t, !locked);
                    }
                    Some(Sources::Failed(detail)) => {
                        message_box(ui, t.sources_failed, Some(detail), true);
                        ui.add_space(8.0);
                        reload = refresh_button(ui, t, !locked);
                    }
                }
            });
        if let Some(choice) = picked {
            self.share.choice = choice;
            self.share.notice = None;
        }
        if reload {
            self.share.load_sources();
        }
    }

    fn share_setup(&mut self, ui: &mut Ui, t: &Strings) {
        let starting = self.share.starting();
        ui.add_space(20.0);
        card(ui, |ui| self.quality_rows(ui, t, !starting));
        ui.add_space(12.0);
        card(ui, |ui| self.token_rows(ui, t, !starting));
        if let Some(notice) = &self.share.notice {
            ui.add_space(12.0);
            let (text, detail) = share_notice_text(t, notice);
            message_box(ui, &text, detail.as_deref(), true);
        }
        ui.add_space(16.0);
        let dialog = matches!(self.share.sources, Some(Sources::Dialog));
        if starting {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(18.0).color(theme::MUTED));
                ui.add_space(6.0);
                let text = if dialog {
                    t.starting_dialog
                } else {
                    t.starting
                };
                ui.label(text);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if secondary_button(ui, t.cancel).clicked() {
                        self.share.stop();
                    }
                });
            });
        } else {
            ui.horizontal(|ui| {
                if dialog {
                    ui.add(
                        egui::Label::new(
                            RichText::new(t.dialog_hint).size(13.0).color(theme::MUTED),
                        )
                        .truncate(),
                    );
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if primary_button(ui, t.start, theme::ACCENT).clicked() {
                        self.start_sharing();
                    }
                });
            });
        }
        ui.add_space(24.0);
    }

    /// Quality, frame rate and audio. Before the start they are saved
    /// choices; while sharing the quality and frame rate change the stream.
    fn quality_rows(&mut self, ui: &mut Ui, t: &Strings, enabled: bool) {
        let (preset, frame_rate, audio) = {
            let p = self.prefs.get();
            (p.preset, p.frame_rate, p.audio)
        };
        if let Some(preset) = setting(ui, t.quality, preset, &presets(), enabled) {
            self.prefs.get_mut().preset = preset;
        }
        ui.add_space(8.0);
        if let Some(rate) = setting(ui, t.frame_rate, frame_rate, &rates(), enabled) {
            self.prefs.get_mut().frame_rate = rate;
        }
        ui.add_space(8.0);
        let mut audio_options = vec![(AudioChoice::System, t.audio_system)];
        if APP_AUDIO {
            audio_options.push((AudioChoice::App, t.audio_app));
        }
        audio_options.push((AudioChoice::Off, t.audio_off));
        let audio = offered_audio(audio);
        if let Some(choice) = setting(ui, t.stat_audio, audio, &audio_options, enabled) {
            self.prefs.get_mut().audio = choice;
        }
        if audio == AudioChoice::App {
            under_setting(ui, |ui| {
                let note = RichText::new(t.audio_app_note)
                    .size(12.0)
                    .color(theme::MUTED);
                ui.add(egui::Label::new(note).wrap());
            });
        }
    }

    /// The token mode, the fixed token, and where viewers connect.
    fn token_rows(&mut self, ui: &mut Ui, t: &Strings, enabled: bool) {
        let mode = self.prefs.get().token_mode;
        let options = [
            (TokenMode::Auto, t.token_auto),
            (TokenMode::Fixed, t.token_fixed),
        ];
        if let Some(mode) = setting(ui, t.invite, mode, &options, enabled) {
            let prefs = self.prefs.get_mut();
            prefs.token_mode = mode;
            if mode == TokenMode::Fixed && prefs.fixed_token.is_none() {
                prefs.fixed_token = Some(Secret::generate());
            }
        }
        under_setting(ui, |ui| {
            let note = match mode {
                TokenMode::Auto => t.token_auto_note,
                TokenMode::Fixed => t.token_fixed_note,
            };
            ui.add(egui::Label::new(RichText::new(note).size(12.0).color(theme::MUTED)).wrap());
            if mode == TokenMode::Fixed {
                ui.add_space(6.0);
                self.fixed_token_row(ui, t, enabled);
            }
        });
        ui.add_space(12.0);
        self.address_rows(ui, t, DEFAULT_PORT);
    }

    fn fixed_token_row(&mut self, ui: &mut Ui, t: &Strings, enabled: bool) {
        let Some(token) = self.prefs.get().fixed_token.clone() else {
            return;
        };
        ui.horizontal(|ui| {
            let text = if self.share.reveal {
                token.expose().to_owned()
            } else {
                token.masked()
            };
            ui.label(RichText::new(text).font(FontId::monospace(13.0)));
            ui.add_space(6.0);
            let toggle = if self.share.reveal { t.hide } else { t.show };
            if link(ui, toggle).clicked() {
                self.share.reveal = !self.share.reveal;
            }
            if enabled && link(ui, t.new_token).clicked() {
                self.prefs.get_mut().fixed_token = Some(Secret::generate());
            }
        });
    }

    /// The address viewers connect to (or why there is none) and the port
    /// to open.
    fn address_rows(&self, ui: &mut Ui, t: &Strings, port: u16) {
        match self.share.address.addr {
            Some(addr) => {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(t.connect_to).size(13.0).color(theme::MUTED));
                    ui.label(
                        RichText::new(format!("[{addr}]:{port}")).font(FontId::monospace(13.0)),
                    );
                });
            }
            None => warning(ui, t.no_address),
        }
        ui.add_space(4.0);
        ui.add(
            egui::Label::new(
                RichText::new(t.port_note.replace("{port}", &port.to_string()))
                    .size(12.0)
                    .color(theme::MUTED),
            )
            .wrap(),
        );
    }

    fn start_sharing(&mut self) {
        let prefs = self.prefs.get_mut();
        let token = match prefs.token_mode {
            TokenMode::Auto => Secret::generate(),
            TokenMode::Fixed => prefs
                .fixed_token
                .get_or_insert_with(Secret::generate)
                .clone(),
        };
        let plan = Plan {
            choice: self.share.choice,
            preset: prefs.preset,
            frame_rate: prefs.frame_rate,
            audio: offered_audio(prefs.audio),
            token,
            name: self.user_name().to_owned(),
            port: DEFAULT_PORT,
        };
        self.share.start(plan);
    }

    fn sharing_view(&mut self, ui: &mut Ui, t: &Strings) {
        self.sharing_header(ui, t);
        column(ui, |ui| {
            ui.add_space(16.0);
            let Some(sharing) = self.share.sharing_mut() else {
                return;
            };
            source_line(ui, t, sharing);
            ui.add_space(10.0);
            preview(ui, t, sharing.previewing);
            ui.add_space(12.0);
            let figures = sharing.figures();
            let viewers = sharing.viewers();
            self.invite_card(ui, t);
            ui.add_space(12.0);
            figure_tiles(ui, t, &figures, viewers.len(), self.share.sharing());
            ui.add_space(12.0);
            card(ui, |ui| self.live_quality(ui, t));
            ui.add_space(12.0);
            ui.columns(2, |cols| {
                card(&mut cols[0], |ui| viewers_list(ui, t, &viewers));
                if let Some(sharing) = self.share.sharing() {
                    card(&mut cols[1], |ui| activity_list(ui, t, sharing));
                }
            });
            ui.add_space(24.0);
        });
    }

    fn sharing_header(&mut self, ui: &mut Ui, t: &Strings) {
        let (rect, _) = ui.allocate_exact_size(
            vec2(ui.available_width(), theme::HEADER_HEIGHT),
            Sense::hover(),
        );
        let painter = ui.painter();
        let title = painter.text(
            rect.left_center() + vec2(24.0, 0.0),
            Align2::LEFT_CENTER,
            t.share,
            theme::semibold(15.0),
            theme::TEXT,
        );
        live_pill(ui, title.right_center() + vec2(12.0, 0.0), t.live);
        ui.painter().hline(
            rect.x_range(),
            rect.bottom() - 0.5,
            Stroke::new(1.0, theme::SIDEBAR),
        );
        let button = egui::Rect::from_min_max(
            rect.right_top() + vec2(-200.0, 10.0),
            rect.right_bottom() - vec2(24.0, 10.0),
        );
        let mut stop = false;
        ui.scope_builder(egui::UiBuilder::new().max_rect(button), |ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                stop = primary_button(ui, t.stop, LEAVE).clicked();
            });
        });
        if stop {
            self.share.stop();
        }
    }

    fn invite_card(&mut self, ui: &mut Ui, t: &Strings) {
        let Some(sharing) = self.share.sharing() else {
            return;
        };
        let addr = self
            .share
            .address
            .addr
            .unwrap_or(std::net::Ipv6Addr::LOCALHOST);
        let invite = sharing.invite(addr);
        let port = sharing.port();
        let reveal = self.share.reveal;
        let copied = self.copied_at.is_some_and(|at| at.elapsed() < COPIED_FOR);
        let mut toggle = false;
        let mut copy = false;
        card(ui, |ui| {
            field_label(ui, t.invite);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let label = if copied { t.copied } else { t.copy };
                copy = primary_button(ui, label, theme::ACCENT).clicked();
                let label = if reveal { t.hide } else { t.show };
                toggle = secondary_button(ui, label).clicked();
                let text = if reveal {
                    invite.to_text()
                } else {
                    invite.to_masked_text()
                };
                Frame::NONE
                    .fill(theme::SIDEBAR)
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(12, 9))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            let text = RichText::new(text).font(FontId::monospace(13.0));
                            ui.add(egui::Label::new(text).truncate());
                        });
                    });
            });
            ui.add_space(8.0);
            self.address_rows(ui, t, port);
        });
        if toggle {
            self.share.reveal = !reveal;
        }
        if copy {
            ui.ctx().copy_text(invite.to_text());
            self.copied_at = Some(Instant::now());
        }
        if copied {
            ui.ctx().request_repaint_after(COPIED_FOR);
        }
    }

    /// The quality being sent, changed at once; the encoder's own lowering.
    fn live_quality(&mut self, ui: &mut Ui, t: &Strings) {
        let Some(sharing) = self.share.sharing() else {
            return;
        };
        let (preset, rate) = sharing.feed.profile;
        let lowered_from = sharing.feed.lowered_from;
        let no_encoder = sharing.feed.no_encoder;
        let mut profile = None;
        if let Some(p) = setting(ui, t.quality, shown_preset(preset), &presets(), true) {
            profile = Some((p, rate));
        }
        ui.add_space(8.0);
        if let Some(r) = setting(ui, t.frame_rate, rate, &rates(), true) {
            profile = Some((preset, r));
        }
        if let Some(from) = lowered_from {
            ui.add_space(10.0);
            let text = t.lowered.replace("{to}", &profile_text((preset, rate)));
            warning(ui, &text);
            ui.add_space(4.0);
            let back = t.go_back.replace("{from}", &profile_text(from));
            if secondary_button(ui, &back).clicked() {
                profile = Some(from);
            }
        }
        if let Some(size) = no_encoder {
            ui.add_space(10.0);
            warning(ui, &t.no_encoder.replace("{size}", &size_text(size)));
        }
        if let Some((p, r)) = profile {
            if let Some(sharing) = self.share.sharing_mut() {
                sharing.set_profile(p, r);
            }
            // The quality picked is the one to start with next time too.
            let prefs = self.prefs.get_mut();
            prefs.preset = shown_preset(p);
            prefs.frame_rate = r;
        }
    }

    /// Whether the share screen is on view, for the preview.
    pub(super) fn share_on_view(&self, fullscreen: bool) -> bool {
        self.screen == Screen::Share && !fullscreen
    }
}

/// A centred column at most [`COLUMN`] wide, scrolling when it is taller
/// than the area.
fn column(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let width = (ui.available_width() - 48.0).clamp(200.0, COLUMN);
            let left = ((ui.available_width() - width) / 2.0).max(0.0);
            ui.horizontal(|ui| {
                ui.add_space(left);
                ui.vertical(|ui| {
                    ui.set_width(width);
                    add(ui);
                });
            });
        });
}

fn card(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    Frame::NONE
        .fill(theme::CARD)
        .stroke(Stroke::new(1.0, theme::BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;
            add(ui);
        });
}

/// Lines under a setting's choices, aligned with them and wrapped.
fn under_setting(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let free = ui.available_rect_before_wrap();
    let rect = egui::Rect::from_min_max(free.min + vec2(LABEL_WIDTH, 0.0), free.max);
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::top_down(Align::Min)),
        add,
    );
}

/// A label and its choices on one row; the choice made, if any.
fn setting<T: Copy + PartialEq>(
    ui: &mut Ui,
    label: &str,
    current: T,
    options: &[(T, &str)],
    enabled: bool,
) -> Option<T> {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(LABEL_WIDTH, 34.0), Sense::hover());
        ui.painter().text(
            rect.left_center(),
            Align2::LEFT_CENTER,
            label,
            theme::semibold(13.0),
            theme::TEXT,
        );
        segmented(ui, current, options, enabled)
    })
    .inner
}

/// Buttons side by side, the current one lit; the one clicked, if another.
fn segmented<T: Copy + PartialEq>(
    ui: &mut Ui,
    current: T,
    options: &[(T, &str)],
    enabled: bool,
) -> Option<T> {
    let mut picked = None;
    Frame::NONE
        .fill(theme::SIDEBAR)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                for &(value, label) in options {
                    let selected = value == current;
                    let color = if selected {
                        Color32::WHITE
                    } else {
                        theme::TEXT
                    };
                    let fill = if selected {
                        theme::ACCENT
                    } else {
                        Color32::TRANSPARENT
                    };
                    let button = egui::Button::new(RichText::new(label).size(13.0).color(color))
                        .fill(fill)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(6))
                        .min_size(vec2(64.0, 28.0));
                    let response = ui.add_enabled(enabled, button);
                    if response.clicked() && !selected {
                        picked = Some(value);
                    }
                }
            });
        });
    picked
}

fn presets() -> [(Preset, &'static str); 3] {
    [
        (Preset::P720, "720p"),
        (Preset::P1080, "1080p"),
        (Preset::P1440, "1440p"),
    ]
}

fn rates() -> [(FrameRate, &'static str); 2] {
    [(FrameRate::Fps30, "30 fps"), (FrameRate::Fps60, "60 fps")]
}

/// The interface offers no Native preset: it shows as 1440p.
fn shown_preset(preset: Preset) -> Preset {
    match preset {
        Preset::Native => Preset::P1440,
        p => p,
    }
}

/// `1080p 60 fps`.
pub(super) fn profile_text((preset, rate): (Preset, FrameRate)) -> String {
    let name = match preset {
        Preset::P720 => "720p",
        Preset::P1080 => "1080p",
        Preset::P1440 => "1440p",
        Preset::Native => "native",
    };
    format!("{name} {} fps", rate.fps())
}

fn size_text(size: Resolution) -> String {
    format!("{}×{}", size.width, size.height)
}

/// A link-coloured clickable text.
fn link(ui: &mut Ui, text: &str) -> egui::Response {
    ui.add(egui::Label::new(RichText::new(text).size(13.0).color(LINK)).sense(Sense::click()))
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn warning(ui: &mut Ui, text: &str) {
    Frame::NONE
        .fill(WARN_FILL)
        .stroke(Stroke::new(1.0, WARN_BORDER))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(text).size(13.0));
        });
}

fn refresh_button(ui: &mut Ui, t: &Strings, enabled: bool) -> bool {
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(t.refresh).size(13.0))
            .fill(theme::CARD)
            .corner_radius(CornerRadius::same(8))
            .min_size(vec2(ui.available_width(), 30.0)),
    )
    .clicked()
}

/// The icon and the line under a listed monitor or window.
fn entry_text(t: &Strings, entry: &SourceEntry) -> (Icon, Option<String>) {
    let mut parts = Vec::new();
    if let Some(size) = entry.size {
        parts.push(size_text(size));
    }
    if entry.primary {
        parts.push(t.primary.to_owned());
    }
    if entry.minimized {
        parts.push(t.minimized.to_owned());
    }
    let icon = match entry.kind {
        CaptureSource::Monitor => Icon::Monitor,
        CaptureSource::Window => Icon::Window,
    };
    (icon, (!parts.is_empty()).then(|| parts.join(" · ")))
}

/// A row of the sidebar's source list.
fn source_row(
    ui: &mut Ui,
    icon: Icon,
    title: &str,
    sub: Option<&str>,
    selected: bool,
    enabled: bool,
) -> egui::Response {
    let height = if sub.is_some() { 46.0 } else { 38.0 };
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), height), sense);
    let fill = if selected {
        theme::BORDER
    } else if enabled && response.hovered() {
        theme::HOVER
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, 8.0, fill);
    let color = if selected || enabled {
        theme::TEXT
    } else {
        theme::MUTED
    };
    let icon_rect =
        egui::Rect::from_center_size(rect.left_center() + vec2(20.0, 0.0), vec2(22.0, 22.0));
    icons::paint(ui.painter(), icon_rect, 18.0, icon, color);
    let painter = ui.painter_at(rect.shrink2(vec2(6.0, 0.0)));
    let text_x = rect.left() + 40.0;
    let title_y = if sub.is_some() {
        rect.top() + 15.0
    } else {
        rect.center().y
    };
    painter.text(
        egui::pos2(text_x, title_y),
        Align2::LEFT_CENTER,
        title,
        theme::semibold(13.0),
        color,
    );
    if let Some(sub) = sub {
        painter.text(
            egui::pos2(text_x, rect.top() + 32.0),
            Align2::LEFT_CENTER,
            sub,
            FontId::proportional(11.5),
            theme::MUTED,
        );
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::RadioButton, enabled, selected, title)
    });
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

/// A small green `LIVE` label starting at `left`.
fn live_pill(ui: &Ui, left: egui::Pos2, text: &str) {
    let galley =
        ui.painter()
            .layout_no_wrap(text.to_owned(), theme::semibold(11.0), Color32::WHITE);
    let size = galley.size() + vec2(14.0, 6.0);
    let rect = egui::Rect::from_min_size(left - vec2(0.0, size.y / 2.0), size);
    ui.painter().rect_filled(rect, 6.0, theme::GREEN);
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, Color32::WHITE);
}

/// What is shared: its kind, name and size.
fn source_line(ui: &mut Ui, t: &Strings, sharing: &Sharing) {
    let shared = &sharing.shared;
    let (icon, kind) = match shared.kind {
        CaptureSource::Monitor => (Icon::Monitor, t.monitor),
        CaptureSource::Window => (Icon::Window, t.window),
    };
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
        icons::paint(ui.painter(), rect, 18.0, icon, theme::TEXT);
        let mut text = kind.to_owned();
        if let Some(name) = &shared.name {
            text.push_str(" · ");
            text.push_str(name);
        }
        if let Some(size) = shared.size {
            text.push_str(" · ");
            text.push_str(&size_text(size));
        }
        ui.add(egui::Label::new(RichText::new(text).size(13.0)).truncate());
    });
    if shared.border {
        ui.label(RichText::new(t.border_note).size(12.0).color(theme::MUTED));
    }
}

/// The picture being sent, 16:9, as large as the column.
fn preview(ui: &mut Ui, t: &Strings, previewing: bool) {
    let width = ui.available_width();
    let height = (width * 9.0 / 16.0).min(PREVIEW_HEIGHT);
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    ui.painter().rect_filled(rect, 10.0, Color32::BLACK);
    if previewing {
        ui.painter()
            .add(video::shape(rect.shrink(1.0), Layer::Preview));
    } else {
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            t.waiting_picture,
            FontId::proportional(14.0),
            theme::MUTED,
        );
    }
}

/// The figures as tiles: viewers, frames sent, bitrate, encoder, audio.
fn figure_tiles(
    ui: &mut Ui,
    t: &Strings,
    figures: &ShareFigures,
    viewers: usize,
    sharing: Option<&Sharing>,
) {
    let target_fps = sharing.map(|s| s.feed.profile.1.fps());
    let sent = match (figures.sent_fps, target_fps) {
        (Some(fps), Some(target)) => format!("{fps:.0} / {target} fps"),
        (None, Some(target)) => format!("– / {target} fps"),
        _ => "–".into(),
    };
    let bitrate = figures
        .mbits
        .map_or("–".to_owned(), |m| format!("{m:.1} Mbit/s"));
    let target = format!("{} {:.1}", t.stat_target, figures.target_mbits);
    let encoder = figures.encoder.map_or("–".to_owned(), backend_name);
    let (audio, reason) = audio_text(t, sharing.and_then(|s| s.audio.as_ref()));
    let tiles: [(&str, String, Option<String>); 5] = [
        (t.stat_viewers, viewers.to_string(), None),
        (t.stat_sent, sent, None),
        (t.stat_bitrate, bitrate, Some(target)),
        (t.stat_encoder, encoder, None),
        (t.stat_audio, audio, reason),
    ];
    ui.columns(tiles.len(), |cols| {
        for (col, (label, value, sub)) in cols.iter_mut().zip(tiles) {
            Frame::NONE
                .fill(theme::CARD)
                .stroke(Stroke::new(1.0, theme::BORDER))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(12, 10))
                .show(col, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(RichText::new(label).size(11.5).color(theme::MUTED));
                    ui.add(
                        egui::Label::new(RichText::new(value).font(theme::semibold(15.0)))
                            .truncate(),
                    );
                    if let Some(sub) = sub {
                        ui.add(
                            egui::Label::new(RichText::new(sub).size(11.0).color(theme::MUTED))
                                .truncate(),
                        );
                    }
                });
        }
    });
}

fn backend_name(backend: Backend) -> String {
    backend.to_string()
}

/// The audio sent, and why there is none.
pub(super) fn audio_text(t: &Strings, plan: Option<&AudioPlan>) -> (String, Option<String>) {
    match plan {
        None => (t.audio_off.to_owned(), None),
        Some(AudioPlan::SystemLoopback) => (t.plan_system.to_owned(), None),
        Some(AudioPlan::Application { .. }) => (t.plan_app.to_owned(), None),
        Some(AudioPlan::Process { .. }) => (t.plan_process.to_owned(), None),
        Some(AudioPlan::Silent(reason)) => {
            let why = match reason {
                SilentReason::UnknownWindowOwner => t.silent_owner,
                SilentReason::ApplicationIsQuiet => t.silent_quiet,
                SilentReason::NoSink => t.silent_no_sink,
                SilentReason::Unsupported => t.silent_unsupported,
                SilentReason::PipeWire(_) => t.silent_pipewire,
                SilentReason::NeedsNewerWindows => t.silent_newer_windows,
                SilentReason::Wasapi(_) => t.silent_wasapi,
            };
            (t.plan_none.to_owned(), Some(why.to_owned()))
        }
    }
}

fn viewers_list(ui: &mut Ui, t: &Strings, viewers: &[crate::share::ViewerRow]) {
    field_label(ui, t.stat_viewers);
    if viewers.is_empty() {
        ui.label(RichText::new(t.viewers_none).size(13.0).color(theme::MUTED));
        return;
    }
    for viewer in viewers {
        ui.horizontal(|ui| {
            ui.add(
                egui::Label::new(RichText::new(&viewer.name).font(theme::semibold(13.0)))
                    .truncate(),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let figures = if viewer.joining {
                    t.joining.to_owned()
                } else {
                    let loss = viewer.loss.map_or("–".to_owned(), |l| format!("{l:.1}%"));
                    format!(
                        "{:.0} ms · {} {loss}",
                        viewer.rtt.as_secs_f64() * 1000.0,
                        t.stat_loss.to_lowercase(),
                    )
                };
                ui.label(RichText::new(figures).size(12.0).color(theme::MUTED));
            });
        });
    }
}

fn activity_list(ui: &mut Ui, t: &Strings, sharing: &Sharing) {
    field_label(ui, t.activity);
    if sharing.feed.activity.is_empty() {
        ui.label(RichText::new(t.nothing_yet).size(13.0).color(theme::MUTED));
        return;
    }
    // Newest first, the last few.
    for line in sharing.feed.activity.iter().rev().take(8) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(clock_text(line.at))
                    .font(FontId::monospace(11.5))
                    .color(theme::MUTED),
            );
            ui.add(egui::Label::new(RichText::new(activity_text(t, &line.what)).size(12.5)).wrap());
        });
    }
}

/// `m:ss` since the start, `h:mm:ss` after an hour.
pub(super) fn clock_text(at: Duration) -> String {
    let s = at.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// A line of the activity list in the interface's language.
pub(super) fn activity_text(t: &Strings, what: &Happened) -> String {
    match what {
        Happened::Joined(name) => t.joined.replace("{name}", name),
        Happened::Left(name, reason) => {
            let text = match reason {
                LeaveReason::Disconnected | LeaveReason::HostStopped => t.left,
                LeaveReason::Protocol | LeaveReason::SlowControl | LeaveReason::Failed => {
                    t.left_lost
                }
            };
            text.replace("{name}", name)
        }
        Happened::Asked(name, preset, rate) => t
            .asked
            .replace("{name}", name)
            .replace("{profile}", &profile_text((*preset, *rate))),
        Happened::Lowered { to, .. } => t.lowered.replace("{to}", &profile_text(*to)),
        Happened::NoEncoder(size) => t.no_encoder.replace("{size}", &size_text(*size)),
    }
}

/// A share notice in the interface's language, with the error's own
/// (English) text under it where it helps.
pub(super) fn share_notice_text(t: &Strings, notice: &ShareNotice) -> (String, Option<String>) {
    match notice {
        ShareNotice::NeedsPipeWire => (t.err_needs_pipewire.into(), None),
        ShareNotice::SourceGone => (t.err_source_gone.into(), None),
        ShareNotice::CaptureFailed(detail) => (t.err_capture.into(), Some(detail.clone())),
        ShareNotice::PortInUse(port) => {
            (t.err_port_in_use.replace("{port}", &port.to_string()), None)
        }
        ShareNotice::Failed(detail) => (t.err_share_failed.into(), Some(detail.clone())),
        ShareNotice::CaptureEnded(detail) => (t.capture_ended.into(), detail.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Lang;

    #[test]
    fn activity_lines_read_well() {
        let t = Lang::En.strings();
        assert_eq!(
            activity_text(t, &Happened::Joined("Ana".into())),
            "Ana joined"
        );
        assert_eq!(
            activity_text(t, &Happened::Left("Ana".into(), LeaveReason::Protocol)),
            "Ana lost the connection"
        );
        assert_eq!(
            activity_text(
                t,
                &Happened::Asked("Alex".into(), Preset::P720, FrameRate::Fps30)
            ),
            "Alex asks for 720p 30 fps"
        );
        let pt = Lang::Pt.strings();
        assert_eq!(
            activity_text(pt, &Happened::Joined("Ana".into())),
            "Ana entrou"
        );
        for lang in [Lang::En, Lang::Pt] {
            let t = lang.strings();
            let lowered = Happened::Lowered {
                from: (Preset::P1440, FrameRate::Fps60),
                to: (Preset::P1080, FrameRate::Fps60),
            };
            assert!(activity_text(t, &lowered).contains("1080p 60 fps"));
            let size = Happened::NoEncoder(Resolution::new(3840, 2160));
            assert!(activity_text(t, &size).contains("3840×2160"));
        }
    }

    #[test]
    fn the_clock_counts_from_the_start() {
        assert_eq!(clock_text(Duration::from_secs(0)), "0:00");
        assert_eq!(clock_text(Duration::from_secs(75)), "1:15");
        assert_eq!(clock_text(Duration::from_secs(3725)), "1:02:05");
    }

    #[test]
    fn no_audio_says_why() {
        let t = Lang::En.strings();
        assert_eq!(audio_text(t, None), ("Off".into(), None));
        assert_eq!(audio_text(t, Some(&AudioPlan::SystemLoopback)).0, "system");
        let silent = AudioPlan::Silent(SilentReason::ApplicationIsQuiet);
        let (text, why) = audio_text(t, Some(&silent));
        assert_eq!(text, "none");
        assert_eq!(why.as_deref(), Some("the application plays no sound"));
    }

    #[test]
    fn notices_fill_in_the_port() {
        let t = Lang::Pt.strings();
        let (text, detail) = share_notice_text(t, &ShareNotice::PortInUse(47600));
        assert!(text.contains("47600"), "{text}");
        assert_eq!(detail, None);
        let (_, detail) = share_notice_text(t, &ShareNotice::Failed("boom".into()));
        assert_eq!(detail.as_deref(), Some("boom"));
    }

    #[test]
    fn the_app_audio_is_offered_where_it_works() {
        let expected = if cfg!(target_os = "linux") {
            AudioChoice::System
        } else {
            AudioChoice::App
        };
        assert_eq!(offered_audio(AudioChoice::App), expected);
        assert_eq!(offered_audio(AudioChoice::Off), AudioChoice::Off);
    }

    #[test]
    fn native_shows_as_1440p() {
        assert_eq!(shown_preset(Preset::Native), Preset::P1440);
        assert_eq!(shown_preset(Preset::P720), Preset::P720);
        assert_eq!(
            profile_text((Preset::P1080, FrameRate::Fps60)),
            "1080p 60 fps"
        );
    }
}
