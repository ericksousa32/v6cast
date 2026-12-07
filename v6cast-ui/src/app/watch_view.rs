//! The watch screen's drawing: the form, the connection under way, and the
//! picture with its controls.

use std::time::Instant;

use egui::{
    pos2, vec2, Align, Align2, Area, Color32, CornerRadius, CursorIcon, FontId, Frame, Id, Key,
    Layout, Margin, Modifiers, Order, Rect, RichText, Sense, Slider, Stroke, TextEdit, Ui,
    ViewportCommand,
};
use v6cast_protocol::FrameRate;
use v6cast_runtime::EndReason;

use super::{header, App};
use crate::i18n::Strings;
use crate::icons::{self, Icon};
use crate::invite::InviteError;
use crate::theme;
use crate::token::TokenError;
use crate::video;
use crate::watch::{AudioState, Figures, Loudness, Notice, Phase, Watching};

/// The overlays on the picture: dark and slightly see-through.
const OVERLAY: Color32 = Color32::from_rgba_premultiplied(16, 17, 19, 230);
/// The height of a row of buttons under a form.
const BUTTON_ROW: f32 = 36.0;
pub(super) const LEAVE: Color32 = Color32::from_rgb(0xc4, 0x32, 0x3b);
pub(super) const ERROR_FILL: Color32 = Color32::from_rgb(0x3d, 0x22, 0x26);
pub(super) const ERROR_BORDER: Color32 = Color32::from_rgb(0x7a, 0x33, 0x3b);
pub(super) const ERROR_TEXT: Color32 = Color32::from_rgb(0xf5, 0xc9, 0xcd);
pub(super) const LINK: Color32 = Color32::from_rgb(0x8f, 0xb0, 0xff);
/// The example address shown in the empty address field.
const ADDRESS_HINT: &str = "[2001:db8::1]:47600";

impl App {
    /// The watch screen in the main area.
    pub(super) fn watch_screen(&mut self, ui: &mut Ui, t: &Strings) {
        if self.watch.watching().is_some() {
            self.watching(ui, t);
        } else {
            header(ui, t.watch);
            self.watch_form(ui, t);
        }
    }

    fn loudness(&self) -> Loudness {
        let prefs = self.prefs.get();
        Loudness {
            muted: prefs.muted,
            volume: prefs.volume,
        }
    }

    fn start_watching(&mut self) {
        // The name typed is remembered, unless it is the login name.
        let name = self.watch.form.name.trim().to_owned();
        self.prefs.get_mut().name = (!name.is_empty() && name != self.login_name).then_some(name);
        let loudness = self.loudness();
        self.watch.connect(loudness);
        self.controls.poke(Instant::now());
    }

    fn watch_form(&mut self, ui: &mut Ui, t: &Strings) {
        let width = 480.0;
        // About the card's height, to centre it.
        let height = if matches!(self.watch.phase, Phase::Connecting(_)) {
            170.0
        } else {
            420.0
        };
        ui.add_space(((ui.available_height() - height) / 2.0).max(24.0));
        ui.vertical_centered(|ui| {
            Frame::NONE
                .fill(theme::CARD)
                .stroke(Stroke::new(1.0, theme::BORDER))
                .corner_radius(CornerRadius::same(14))
                .inner_margin(Margin::same(28))
                .show(ui, |ui| {
                    ui.set_width(width - 56.0);
                    ui.with_layout(Layout::top_down(Align::Min), |ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui.label(RichText::new(t.watch_card).font(theme::semibold(22.0)));
                        ui.label(RichText::new(t.watch_card_sub).color(theme::MUTED));
                        ui.add_space(12.0);
                        if let Phase::Connecting(connecting) = &self.watch.phase {
                            let addr = connecting.addr;
                            self.connecting(ui, t, &addr.to_string());
                        } else {
                            self.form_fields(ui, t);
                        }
                    });
                });
        });
    }

    fn connecting(&mut self, ui: &mut Ui, t: &Strings, addr: &str) {
        ui.horizontal(|ui| {
            ui.add(egui::Spinner::new().size(18.0).color(theme::MUTED));
            ui.add_space(6.0);
            ui.label(format!("{} {addr}", t.connecting));
        });
        ui.add_space(12.0);
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), BUTTON_ROW),
            Layout::right_to_left(Align::Center),
            |ui| {
                if secondary_button(ui, t.cancel).clicked() {
                    self.watch.leave();
                }
            },
        );
    }

    fn form_fields(&mut self, ui: &mut Ui, t: &Strings) {
        let mut submit = false;
        let form = &mut self.watch.form;
        if form.manual {
            field_label(ui, t.address);
            submit |= text_field(ui, &mut form.address, ADDRESS_HINT, true, false);
            ui.add_space(8.0);
            field_label(ui, t.token);
            submit |= text_field(ui, &mut form.token, "", false, true);
        } else {
            field_label(ui, t.invite);
            submit |= text_field(ui, &mut form.invite, t.invite_hint, true, false);
        }
        ui.add_space(8.0);
        field_label(ui, t.your_name);
        submit |= text_field(ui, &mut form.name, "", false, false);
        if let Some(notice) = &form.notice {
            ui.add_space(8.0);
            notice_box(ui, t, notice);
        }
        ui.add_space(12.0);
        let mut toggle = false;
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), BUTTON_ROW),
            Layout::left_to_right(Align::Center),
            |ui| {
                let switch = if form.manual {
                    t.manual_off
                } else {
                    t.manual_on
                };
                toggle = ui
                    .add(egui::Label::new(RichText::new(switch).color(LINK)).sense(Sense::click()))
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .clicked();
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    submit |= primary_button(ui, t.connect, theme::ACCENT).clicked();
                });
            },
        );
        if toggle {
            form.manual = !form.manual;
            form.notice = None;
        }
        if submit {
            self.start_watching();
        }
    }

    /// The picture with its controls, filling `ui`.
    fn watching(&mut self, ui: &mut Ui, t: &Strings) {
        let now = Instant::now();
        let rect = ui.max_rect();
        let ctx = ui.ctx().clone();
        let fullscreen = is_fullscreen(&ctx);
        let response = ui.interact(rect, Id::unique("picture"), Sense::click());
        ui.painter().rect_filled(rect, 0.0, Color32::BLACK);
        let Some(watching) = self.watch.watching_mut() else {
            return;
        };
        if watching.picture.is_some() {
            ui.painter().add(video::shape(rect, video::Layer::Watch));
        } else {
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                t.waiting_picture,
                FontId::proportional(15.0),
                theme::MUTED,
            );
        }
        let figures = watching.figures();
        let host = host_label(watching);
        let local_host = watching.local_host;

        // Keys and activity.
        let (moved, f11, esc, m) = ui.input_mut(|i| {
            (
                i.pointer.delta() != egui::Vec2::ZERO
                    || i.pointer.any_pressed()
                    || i.smooth_scroll_delta != egui::Vec2::ZERO,
                i.consume_key(Modifiers::NONE, Key::F11),
                i.consume_key(Modifiers::NONE, Key::Escape),
                i.consume_key(Modifiers::NONE, Key::M),
            )
        });
        if moved || f11 || esc || m {
            self.controls.poke(now);
        }
        if f11 || response.double_clicked() {
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(!fullscreen));
        }
        if esc && fullscreen {
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
        }
        if m {
            self.toggle_mute();
        }

        let show_stats = self.prefs.get().show_stats;
        if show_stats {
            stats_panel(ui, t, rect, &figures);
        }
        if !self.controls.visible(now, self.bar_held) {
            self.volume_open = false;
            if response.contains_pointer() {
                ctx.set_cursor_icon(CursorIcon::None);
            }
            return;
        }
        if let Some(wait) = self.controls.hide_in(now) {
            ctx.request_repaint_after(wait);
        }
        host_badge(ui, t, rect, &host, &figures, local_host);
        let bar = Area::new(Id::unique("watch_bar"))
            .order(Order::Foreground)
            .pivot(Align2::CENTER_BOTTOM)
            .fixed_pos(pos2(rect.center().x, rect.bottom() - 24.0))
            .show(&ctx, |ui| {
                Frame::NONE
                    .fill(OVERLAY)
                    .stroke(Stroke::new(1.0, theme::CARD))
                    .corner_radius(CornerRadius::same(14))
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            self.volume_group(ui, t, figures.muted);
                            let stats = icon_button(ui, Icon::Stats, t.stats, show_stats);
                            if stats.clicked() {
                                self.prefs.get_mut().show_stats = !show_stats;
                            }
                            let (icon, tip) = if fullscreen {
                                (Icon::ExitFullscreen, t.exit_fullscreen)
                            } else {
                                (Icon::Fullscreen, t.fullscreen)
                            };
                            if icon_button(ui, icon, tip, false).clicked() {
                                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(!fullscreen));
                            }
                            ui.add_space(4.0);
                            if primary_button(ui, t.leave, LEAVE).clicked() {
                                self.watch.leave();
                            }
                        });
                    });
            });
        self.bar_held = bar.response.contains_pointer();
    }

    /// The mute button, with the volume slider beside it while the pointer
    /// is on either.
    fn volume_group(&mut self, ui: &mut Ui, t: &Strings, muted: bool) {
        let group = ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let (icon, tip) = if muted {
                (Icon::SpeakerMuted, t.unmute)
            } else {
                (Icon::Speaker, t.mute)
            };
            if icon_button(ui, icon, tip, muted).clicked() {
                self.toggle_mute();
            }
            let mut dragging = false;
            if self.volume_open {
                let mut volume = self.prefs.get().volume;
                ui.spacing_mut().slider_width = 110.0;
                let slider = ui.add(
                    Slider::new(&mut volume, 0..=100)
                        .show_value(false)
                        .trailing_fill(true),
                );
                let slider = slider.on_hover_text(t.volume);
                dragging = slider.dragged();
                if slider.changed() {
                    self.set_volume(volume);
                }
                ui.add_sized(
                    vec2(34.0, 20.0),
                    egui::Label::new(
                        RichText::new(format!("{volume}%"))
                            .size(12.0)
                            .color(theme::MUTED),
                    ),
                );
            }
            dragging
        });
        let dragging = group.inner;
        self.volume_open = dragging || ui.rect_contains_pointer(group.response.rect);
    }

    fn toggle_mute(&mut self) {
        let Some(watching) = self.watch.watching() else {
            return;
        };
        let muted = !watching.muted();
        self.prefs.get_mut().muted = muted;
        let loudness = self.loudness();
        if let Some(watching) = self.watch.watching() {
            watching.set_loudness(loudness);
        }
    }

    fn set_volume(&mut self, volume: u8) {
        let prefs = self.prefs.get_mut();
        prefs.volume = volume.min(100);
        // Moving the slider means wanting to hear.
        prefs.muted = false;
        let loudness = self.loudness();
        if let Some(watching) = self.watch.watching() {
            watching.set_loudness(loudness);
        }
    }
}

/// Whether the window is in full screen.
pub(super) fn is_fullscreen(ctx: &egui::Context) -> bool {
    ctx.input(|i| i.viewport().fullscreen.unwrap_or(false))
}

fn host_label(watching: &Watching) -> String {
    match watching.host_name() {
        "" => watching.addr.ip().to_string(),
        name => name.to_owned(),
    }
}

/// `1920×1080 · 60 fps`, from what the host announced.
fn stream_text(figures: &Figures) -> Option<String> {
    let s = figures.stream?;
    let fps = match s.frame_rate {
        FrameRate::Fps30 => 30,
        FrameRate::Fps60 => 60,
    };
    Some(format!("{}×{} · {fps} fps", s.width, s.height))
}

fn host_badge(ui: &Ui, t: &Strings, rect: Rect, host: &str, figures: &Figures, local: bool) {
    Area::new(Id::unique("watch_host"))
        .order(Order::Foreground)
        .fixed_pos(rect.min + vec2(16.0, 16.0))
        .show(ui.ctx(), |ui| {
            ui.set_max_width((rect.width() - 32.0).max(120.0));
            Frame::NONE
                .fill(OVERLAY)
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (dot, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                        ui.painter().circle_filled(dot.center(), 4.0, theme::LIVE);
                        ui.label(RichText::new(host).font(theme::semibold(14.0)));
                        if let Some(text) = stream_text(figures) {
                            ui.label(RichText::new(format!("· {text}")).color(theme::MUTED));
                        }
                    });
                    if local && figures.muted {
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new(t.local_host_muted)
                                .size(12.0)
                                .color(theme::MUTED),
                        );
                    }
                });
        });
}

fn stats_panel(ui: &Ui, t: &Strings, rect: Rect, figures: &Figures) {
    let dash = "–".to_string();
    let audio = match &figures.audio {
        Some(AudioState::Playing(backend)) if figures.muted => {
            format!("{backend} · {}", t.audio_muted)
        }
        Some(AudioState::Playing(backend)) => backend.clone(),
        Some(AudioState::NotSent) => t.audio_none.into(),
        Some(AudioState::Unavailable) => t.audio_unavailable.into(),
        Some(AudioState::Waiting) | None => t.audio_waiting.into(),
    };
    let rows = [
        (t.stat_stream, stream_text(figures).unwrap_or(dash.clone())),
        (t.stat_shown, format!("{} fps", figures.shown_fps)),
        (
            t.stat_rtt,
            format!("{:.0} ms", figures.rtt.as_secs_f64() * 1000.0),
        ),
        (
            t.stat_bitrate,
            figures
                .mbits
                .map_or(dash.clone(), |m| format!("{m:.1} Mbit/s")),
        ),
        (
            t.stat_decoder,
            figures.picture.map_or(dash, |(size, backend)| {
                let announced = figures
                    .stream
                    .map(|s| (u32::from(s.width), u32::from(s.height)));
                if announced == Some((size.width, size.height)) {
                    backend.to_string()
                } else {
                    format!("{backend} · {size}")
                }
            }),
        ),
        (t.stat_audio, audio),
    ];
    Area::new(Id::unique("watch_stats"))
        .order(Order::Foreground)
        .pivot(Align2::RIGHT_TOP)
        .fixed_pos(pos2(rect.right() - 16.0, rect.top() + 16.0))
        .show(ui.ctx(), |ui| {
            Frame::NONE
                .fill(OVERLAY)
                .corner_radius(CornerRadius::same(10))
                .inner_margin(Margin::symmetric(14, 12))
                .show(ui, |ui| {
                    ui.set_width(260.0);
                    ui.spacing_mut().item_spacing.y = 6.0;
                    for (key, value) in rows {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(key).size(13.0).color(theme::MUTED));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.add(
                                    egui::Label::new(RichText::new(value).size(13.0)).truncate(),
                                );
                            });
                        });
                    }
                });
        });
}

pub(super) fn field_label(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text.to_uppercase())
            .font(theme::semibold(12.0))
            .color(theme::MUTED),
    );
}

/// A single-line field; `true` when Enter was pressed in it.
pub(super) fn text_field(
    ui: &mut Ui,
    text: &mut String,
    hint: &str,
    mono: bool,
    password: bool,
) -> bool {
    let font = if mono {
        FontId::monospace(13.0)
    } else {
        FontId::proportional(14.0)
    };
    let response = ui.add(
        TextEdit::singleline(text)
            .hint_text(hint)
            .font(font)
            .password(password)
            .background_color(theme::SIDEBAR)
            .margin(Margin::symmetric(12, 10))
            .desired_width(f32::INFINITY),
    );
    response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))
}

fn notice_box(ui: &mut Ui, t: &Strings, notice: &Notice) {
    let (text, detail) = notice_text(t, notice);
    message_box(ui, &text, detail.as_deref(), notice.is_error());
}

/// A boxed message: red for an error, plain for news; `detail` (the
/// error's own text) under it, smaller.
pub(super) fn message_box(ui: &mut Ui, text: &str, detail: Option<&str>, error: bool) {
    let (fill, border, color) = if error {
        (ERROR_FILL, ERROR_BORDER, ERROR_TEXT)
    } else {
        (theme::SIDEBAR, theme::BORDER, theme::TEXT)
    };
    Frame::NONE
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(text).size(13.0).color(color));
            if let Some(detail) = detail {
                ui.label(RichText::new(detail).size(12.0).color(theme::MUTED));
            }
        });
}

/// The notice in the interface's language, with the error's own (English)
/// text under it where it helps.
pub(super) fn notice_text(t: &Strings, notice: &Notice) -> (String, Option<String>) {
    let text = match notice {
        Notice::Invite(e) | Notice::Address(e) => match e {
            InviteError::NotAnInvite => t.err_not_invite,
            InviteError::BadAddress => t.err_bad_address,
            InviteError::BadPort => t.err_bad_port,
            InviteError::NoToken => t.err_no_token,
            InviteError::BadEncoding => t.err_bad_encoding,
            InviteError::Token(TokenError::TooShort) => t.err_token_short,
            InviteError::Token(TokenError::TooLong) => t.err_token_long,
        },
        Notice::Token(TokenError::TooShort) => t.err_token_short,
        Notice::Token(TokenError::TooLong) => t.err_token_long,
        Notice::NameEmpty => t.err_name_empty,
        Notice::NameTooLong => t.err_name_long,
        Notice::Rejected => t.err_rejected,
        Notice::NoAnswer(port) => {
            return (t.err_no_answer.replace("{port}", &port.to_string()), None);
        }
        Notice::NoRoute => t.err_no_route,
        Notice::Unreachable(detail) => {
            return (t.err_unreachable.into(), Some(technical(t, detail)))
        }
        Notice::NoDecoder(detail) => return (t.err_no_decoder.into(), Some(technical(t, detail))),
        Notice::Failed(detail) => return (t.err_failed.into(), Some(technical(t, detail))),
        Notice::Ended(reason) => match reason {
            EndReason::HostClosed | EndReason::Stopped => t.ended_host,
            EndReason::Disconnected => t.ended_lost,
            EndReason::Protocol => t.ended_protocol,
            EndReason::DecoderFailed => t.ended_decoder,
        },
    };
    (text.into(), None)
}

/// The system's own (English) text of an error, labelled as such.
pub(super) fn technical(t: &Strings, detail: &str) -> String {
    t.technical_detail.replace("{detail}", detail)
}

/// A square button with an icon and a tooltip; `on` keeps it lit.
pub(super) fn icon_button(ui: &mut Ui, icon: Icon, tip: &str, on: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(40.0, 36.0), Sense::click());
    let fill = if response.hovered() {
        theme::HOVER
    } else if on {
        theme::BORDER
    } else {
        theme::CARD
    };
    ui.painter().rect_filled(rect, 8.0, fill);
    icons::paint(ui.painter(), rect, 20.0, icon, theme::TEXT);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tip));
    response.on_hover_text(tip)
}

pub(super) fn primary_button(ui: &mut Ui, text: &str, fill: Color32) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(text)
                .font(theme::semibold(14.0))
                .color(Color32::WHITE),
        )
        .fill(fill)
        .corner_radius(CornerRadius::same(8))
        .min_size(vec2(0.0, 36.0)),
    )
}

pub(super) fn secondary_button(ui: &mut Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).size(14.0))
            .fill(theme::BORDER)
            .corner_radius(CornerRadius::same(8))
            .min_size(vec2(0.0, 36.0)),
    )
}
