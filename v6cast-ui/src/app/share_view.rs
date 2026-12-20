//! The share screen's drawing, as in the interface prototype.
//!
//! * The sidebar lists what can be shared.
//! * Before the start: the preview's frame next to the quality and the
//!   audio, the invite card (ready to send before the start), and Start
//!   with the port to open.
//! * While sharing: a header with the time on air, Copy invite and Stop;
//!   the preview, four figures and the quality on the left; the viewers and
//!   the activity in a panel on the right.

use std::net::{Ipv6Addr, SocketAddrV6};
use std::time::{Duration, Instant};

use egui::{
    pos2, vec2, Align, Align2, Color32, CornerRadius, FontId, Frame, Layout, Margin, Painter, Rect,
    RichText, ScrollArea, Sense, Stroke, TextEdit, Ui, UiBuilder,
};
use v6cast_media::audio::{AudioPlan, SilentReason};
use v6cast_media::capture::{CaptureSource, SourceEntry};
use v6cast_media::Resolution;
use v6cast_net::addr::unmapped_ip;
use v6cast_net::discovery::{LocalAddress, Reach};
use v6cast_protocol::{FrameRate, Preset};
use v6cast_runtime::LeaveReason;

use super::watch_view::{field_label, message_box, primary_button, secondary_button, LEAVE};
use super::{App, Screen};
use crate::i18n::Strings;
use crate::invite::{Invite, DEFAULT_PORT};
use crate::prefs::{AudioChoice, TokenMode};
use crate::share::{
    Choice, Happened, Phase, Plan, ShareFigures, ShareNotice, Sharing, Signal, Sources, ViewerRow,
    SOURCES_EVERY,
};
use crate::theme;
use crate::token::{Secret, TokenError};
use crate::video::{self, Layer};

/// How long "Copied" shows after a copy.
const COPIED_FOR: Duration = Duration::from_secs(2);
/// How often the figures are drawn again while sharing.
pub(super) const FIGURES_EVERY: Duration = Duration::from_millis(500);
/// The widest the screen before the start gets.
const SETUP_WIDTH: f32 = 900.0;
/// The preview's frame before the start.
const SETUP_PREVIEW: egui::Vec2 = vec2(400.0, 225.0);
/// The tallest the preview gets while sharing.
const LIVE_PREVIEW_HEIGHT: f32 = 300.0;
/// The viewers and activity panel while sharing.
const PANEL_WIDTH: f32 = 240.0;
/// Width of the question asked before sharing a whole monitor.
const CONFIRM_WIDTH: f32 = 340.0;
/// The width the preset and frame rate pickers need side by side.
const SIDE_BY_SIDE: f32 = 360.0;
/// A sidebar thumbnail.
const THUMB: egui::Vec2 = vec2(56.0, 34.0);
/// The corners of a thumbnail picture.
const THUMB_RADIUS: f32 = 3.0;

const WARN_FILL: Color32 = Color32::from_rgb(0x3a, 0x30, 0x20);
const WARN_BORDER: Color32 = Color32::from_rgb(0x6b, 0x54, 0x26);
const WARN_TEXT: Color32 = Color32::from_rgb(0xf3, 0xe3, 0xc3);
const WARN_ICON: Color32 = Color32::from_rgb(0xf0, 0xb7, 0x5a);
const LIVE_FILL: Color32 = Color32::from_rgb(0x1f, 0x3b, 0x2c);
const LIVE_TEXT: Color32 = Color32::from_rgb(0x7e, 0xe2, 0xa8);
const BAR_OFF: Color32 = Color32::from_rgb(0x4a, 0x4d, 0x55);
const BAR_POOR: Color32 = Color32::from_rgb(0xe0, 0x5a, 0x5a);
/// Colours of the viewers' avatars, picked by name.
const AVATARS: [Color32; 6] = [
    Color32::from_rgb(0x7c, 0x4d, 0xdb),
    Color32::from_rgb(0x1f, 0x7a, 0x8c),
    Color32::from_rgb(0xa2, 0x3d, 0x6b),
    Color32::from_rgb(0x8a, 0x6d, 0x1f),
    Color32::from_rgb(0x2f, 0x6f, 0xb5),
    Color32::from_rgb(0x1f, 0x7a, 0x4d),
];
/// The screen drawn in the thumbnails and the preview's frame.
const DESK: Color32 = Color32::from_rgb(0x0d, 0x15, 0x22);
const DESK_WINDOW: Color32 = Color32::from_rgb(0x1c, 0x26, 0x35);
const DESK_TITLE: Color32 = Color32::from_rgb(0x26, 0x34, 0x4a);
const DESK_OTHER: Color32 = Color32::from_rgb(0x1a, 0x22, 0x30);
const DESK_BAR: Color32 = Color32::from_rgb(0x11, 0x1a, 0x28);
const DESK_TEXT: Color32 = Color32::from_rgb(0x3a, 0x4a, 0x63);

impl App {
    /// The share screen in the main area.
    pub(super) fn share_screen(&mut self, ui: &mut Ui, t: &Strings) {
        self.share.address.refresh(Instant::now());
        if self.share.sharing().is_some() {
            self.live_view(ui, t);
        } else {
            self.setup_view(ui, t);
        }
    }

    /// Whether the share screen is on view, for the preview.
    pub(super) fn share_on_view(&self, fullscreen: bool) -> bool {
        self.screen == Screen::Share && !fullscreen
    }

    /// The sources in the sidebar. Before the start a click picks one;
    /// while sharing it changes what is shared.
    pub(super) fn share_sources(&mut self, ui: &mut Ui, t: &Strings) {
        if self.share.refresh_sources(Instant::now()) {
            ui.ctx().request_repaint_after(SOURCES_EVERY);
        }
        self.sync_thumbs(ui.ctx());
        let live = self.share.sharing();
        let can_switch = live.is_some_and(Sharing::can_switch);
        let enabled = match &self.share.phase {
            Phase::Setup => true,
            Phase::Starting(_) => false,
            Phase::Sharing(_) => can_switch,
        };
        // While sharing through the desktop's dialog, the kind shared.
        let kind = live.map_or(self.share.choice.kind, |s| s.shared.kind);
        let mut picked = None;
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                match self.share.sources.as_ref() {
                    None => {}
                    Some(Sources::Dialog) => {
                        for (row_kind, label, title) in [
                            (CaptureSource::Monitor, t.monitor, t.monitors),
                            (CaptureSource::Window, t.window, t.windows),
                        ] {
                            section(ui, title);
                            let selected = kind == row_kind;
                            if source_row(ui, row_kind, None, label, None, selected, enabled)
                                .clicked()
                            {
                                picked = Some(Choice {
                                    kind: row_kind,
                                    id: None,
                                });
                            }
                        }
                        if live.is_none() {
                            ui.add_space(12.0);
                            note(ui, t.dialog_note);
                        }
                    }
                    Some(Sources::Listed(list)) => {
                        let choice = self.share.choice;
                        for (row_kind, title) in [
                            (CaptureSource::Monitor, t.monitors),
                            (CaptureSource::Window, t.windows),
                        ] {
                            let entries: Vec<&SourceEntry> =
                                list.iter().filter(|e| e.kind == row_kind).collect();
                            if entries.is_empty() {
                                continue;
                            }
                            section(ui, title);
                            for entry in entries {
                                let sub = entry_detail(t, entry);
                                let selected = choice.is(entry);
                                let thumb = self
                                    .thumb_textures
                                    .get(&(entry.kind, entry.id))
                                    .map(|(_, texture)| texture);
                                let response = source_row(
                                    ui,
                                    entry.kind,
                                    thumb,
                                    entry.label(),
                                    sub.as_deref(),
                                    selected,
                                    enabled,
                                );
                                if response.clicked() && !selected {
                                    picked = Some(Choice {
                                        kind: entry.kind,
                                        id: Some(entry.id),
                                    });
                                }
                            }
                        }
                    }
                    Some(Sources::Failed) => message_box(ui, t.sources_failed, true),
                }
            });
        if let Some(choice) = picked {
            if self.share.sharing().is_some() {
                self.share.pick_while_sharing(choice);
            } else {
                self.share.choice = choice;
                self.share.notice = None;
            }
        }
    }

    /// Puts the new thumbnails on the GPU and lets go of those whose source
    /// is gone or has no picture.
    fn sync_thumbs(&mut self, ctx: &egui::Context) {
        let share = &self.share;
        self.thumb_textures.retain(|key, _| {
            share
                .thumbs
                .get(key)
                .is_some_and(|thumb| thumb.picture.is_some())
        });
        for (key, thumb) in &share.thumbs {
            let Some(picture) = &thumb.picture else {
                continue;
            };
            let image = || {
                egui::ColorImage::from_rgba_unmultiplied(
                    [picture.size.width as usize, picture.size.height as usize],
                    &picture.rgba,
                )
            };
            match self.thumb_textures.get_mut(key) {
                Some((version, _)) if *version == thumb.version => {}
                Some((version, texture)) => {
                    texture.set(image(), egui::TextureOptions::LINEAR);
                    *version = thumb.version;
                }
                None => {
                    let texture =
                        ctx.load_texture("thumbnail", image(), egui::TextureOptions::LINEAR);
                    self.thumb_textures.insert(*key, (thumb.version, texture));
                }
            }
        }
    }

    /// What is picked, as the header and the preview's frame name it.
    fn chosen_name(&self, t: &Strings) -> String {
        let choice = self.share.choice;
        if let Some(Sources::Listed(list)) = &self.share.sources {
            if let Some(entry) = list.iter().find(|e| choice.is(e)) {
                return entry.label().to_owned();
            }
        }
        match choice.kind {
            CaptureSource::Monitor => t.monitor.to_owned(),
            CaptureSource::Window => t.window.to_owned(),
        }
    }

    // Before the start.

    fn setup_view(&mut self, ui: &mut Ui, t: &Strings) {
        let name = self.chosen_name(t);
        title_bar(ui, |ui| {
            ui.label(RichText::new(t.share).font(theme::semibold(15.0)));
            ui.label(RichText::new("·").color(theme::MUTED));
            ui.add(egui::Label::new(RichText::new(&name).color(theme::MUTED)).truncate());
        });
        let enabled = !self.share.starting();
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                Frame::NONE.inner_margin(Margin::same(24)).show(ui, |ui| {
                    let width = ui.available_width().min(SETUP_WIDTH - 48.0);
                    ui.set_width(width);
                    ui.spacing_mut().item_spacing.y = 6.0;
                    let kind = self.share.choice.kind;
                    let live = self.share.setup_previewing();
                    // Linux: the desktop's dialog picks the source at the start.
                    let note = matches!(self.share.sources, Some(Sources::Dialog));
                    if width >= SETUP_PREVIEW.x + 24.0 + 280.0 {
                        ui.horizontal_top(|ui| {
                            setup_preview(ui, t, kind, &name, SETUP_PREVIEW.x, live, note);
                            ui.add_space(24.0);
                            let rest = ui.available_width();
                            ui.vertical(|ui| {
                                ui.set_width(rest);
                                self.setup_choices(ui, t, enabled);
                            });
                        });
                    } else {
                        setup_preview(ui, t, kind, &name, width, live, note);
                        ui.add_space(14.0);
                        self.setup_choices(ui, t, enabled);
                    }
                    ui.add_space(20.0);
                    self.setup_invite(ui, t, enabled);
                    if let Some(notice) = &self.share.notice {
                        ui.add_space(14.0);
                        message_box(ui, &share_notice_text(t, notice), true);
                    }
                    ui.add_space(20.0);
                    self.start_row(ui, t);
                });
            });
    }

    /// Quality, frame rate and audio, as saved choices.
    fn setup_choices(&mut self, ui: &mut Ui, t: &Strings, enabled: bool) {
        let (preset, frame_rate, audio) = {
            let p = self.prefs.get();
            (shown_preset(p.preset), p.frame_rate, p.audio)
        };
        field_label(ui, t.quality);
        let (p, r) = profile_choice(ui, (preset, frame_rate), enabled);
        if let Some(p) = p {
            self.prefs.get_mut().preset = p;
        }
        if let Some(r) = r {
            self.prefs.get_mut().frame_rate = r;
        }
        ui.add_space(14.0);
        field_label(ui, t.stat_audio);
        let options = [
            (AudioChoice::On, t.audio_on),
            (AudioChoice::Off, t.audio_off),
        ];
        ui.horizontal(|ui| {
            if let Some(choice) = segmented(ui, audio, &options, enabled) {
                self.prefs.get_mut().audio = choice;
            }
        });
    }

    /// The token of the next session and the invite that carries it, or
    /// why the fixed token cannot be used.
    fn setup_token(&mut self) -> Result<Secret, TokenError> {
        match self.prefs.get().token_mode {
            TokenMode::Auto => Ok(self.share.next_token.clone()),
            TokenMode::Fixed => match &self.token_draft {
                Some(draft) => Secret::new(draft.clone()),
                None => Ok(self
                    .prefs
                    .get_mut()
                    .fixed_token
                    .get_or_insert_with(Secret::generate)
                    .clone()),
            },
        }
    }

    fn setup_invite(&mut self, ui: &mut Ui, t: &Strings, enabled: bool) {
        let mode = self.prefs.get().token_mode;
        card(ui, |ui| {
            row(ui, 38.0, |ui| {
                ui.label(RichText::new(t.invite).font(theme::semibold(15.0)));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let options = [
                        (TokenMode::Auto, t.token_auto),
                        (TokenMode::Fixed, t.token_fixed),
                    ];
                    if let Some(mode) = segmented(ui, mode, &options, enabled) {
                        let prefs = self.prefs.get_mut();
                        prefs.token_mode = mode;
                        if mode == TokenMode::Fixed && prefs.fixed_token.is_none() {
                            prefs.fixed_token = Some(Secret::generate());
                        }
                        self.token_draft = None;
                    }
                });
            });
            if self.prefs.get().token_mode == TokenMode::Fixed {
                ui.add_space(4.0);
                self.fixed_token_field(ui, t, enabled);
            }
            ui.add_space(4.0);
            self.invite_address_field(ui, t, enabled);
            let invite = self.setup_token().ok().map(|token| {
                Invite::new(
                    SocketAddrV6::new(self.viewers_ip(), DEFAULT_PORT, 0, 0),
                    token,
                )
            });
            self.invite_row(ui, t, invite.as_ref());
            note(ui, t.invite_send_hint);
            if self.invite_ip().is_none() {
                ui.add_space(4.0);
                warning(ui, t.no_address, None);
            }
        });
    }

    /// Which of this computer's addresses the invite carries: the public
    /// IPv6 address by itself, or one picked (a VPN's, the local network's).
    /// Shown when there is more than one to pick from; the addresses
    /// themselves only while the invite is shown.
    fn invite_address_field(&mut self, ui: &mut Ui, t: &Strings, enabled: bool) {
        let local = self.share.address.local.clone();
        if local.is_empty() {
            return;
        }
        let reveal = self.share.reveal;
        let label = |a: &LocalAddress| {
            let kind = match a.reach {
                Reach::Internet => t.address_public_v6,
                Reach::PrivateIpv6 => t.address_private_v6,
                Reach::Ipv4 => "IPv4",
            };
            let mut text = format!("{} · {kind}", a.interface);
            if reveal {
                text.push_str(&format!(" · {}", unmapped_ip(a.addr)));
            }
            text
        };
        let picked = self.prefs.get().invite_address;
        let current = picked.and_then(|ip| local.iter().find(|a| a.addr == ip));
        let selected = current.map_or_else(|| t.address_auto.to_owned(), label);
        let mut choice = current.map(|a| a.addr);
        ui.label(
            RichText::new(t.invite_address)
                .size(13.0)
                .color(theme::MUTED),
        );
        ui.add_enabled_ui(enabled, |ui| {
            egui::ComboBox::from_id_salt("invite-address")
                .selected_text(selected)
                .width(ui.available_width())
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut choice, None, t.address_auto);
                    for a in &local {
                        ui.selectable_value(&mut choice, Some(a.addr), label(a));
                    }
                });
        });
        if choice != current.map(|a| a.addr) {
            self.prefs.get_mut().invite_address = choice;
        }
    }

    /// The fixed token, typed or kept; saved once it is long enough.
    fn fixed_token_field(&mut self, ui: &mut Ui, t: &Strings, enabled: bool) {
        let draft = self.token_draft.get_or_insert_with(|| {
            self.prefs
                .get()
                .fixed_token
                .as_ref()
                .map_or(String::new(), |s| s.expose().to_owned())
        });
        ui.label(RichText::new(t.fixed_label).size(13.0).color(theme::MUTED));
        let response = ui.add_enabled(
            enabled,
            TextEdit::singleline(draft)
                .password(!self.share.reveal)
                .font(FontId::monospace(13.0))
                .background_color(theme::SIDEBAR)
                .margin(Margin::symmetric(12, 9))
                .desired_width(f32::INFINITY),
        );
        match Secret::new(draft.trim()) {
            Ok(secret) => {
                if response.changed() {
                    self.prefs.get_mut().fixed_token = Some(secret);
                }
            }
            Err(e) => {
                let text = match e {
                    TokenError::TooShort => t.err_token_short,
                    TokenError::TooLong => t.err_token_long,
                };
                ui.label(RichText::new(text).size(12.0).color(WARN_ICON));
            }
        }
    }

    /// The invite, masked unless shown, with Show and Copy. `None`: there
    /// is none to give (the fixed token is not valid).
    fn invite_row(&mut self, ui: &mut Ui, t: &Strings, invite: Option<&Invite>) {
        let reveal = self.share.reveal;
        let copied = self.copied_at.is_some_and(|at| at.elapsed() < COPIED_FOR);
        let mut toggle = false;
        let mut copy = false;
        right_row(ui, 40.0, |ui| {
            let label = if copied { t.copied } else { t.copy_short };
            copy = ui
                .add_enabled_ui(invite.is_some(), |ui| {
                    primary_button(ui, label, theme::ACCENT)
                })
                .inner
                .clicked();
            let label = if reveal { t.hide } else { t.show };
            toggle = secondary_button(ui, label).clicked();
            let text = invite.map_or(String::new(), |i| {
                if reveal {
                    i.to_text()
                } else {
                    i.to_masked_text()
                }
            });
            Frame::NONE
                .fill(theme::SIDEBAR)
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        let text = RichText::new(text)
                            .font(FontId::monospace(13.0))
                            .color(theme::TEXT);
                        ui.add(egui::Label::new(text).truncate());
                    });
                });
        });
        if toggle {
            self.share.reveal = !reveal;
        }
        if let (true, Some(invite)) = (copy, invite) {
            ui.ctx().copy_text(invite.to_text());
            self.copied_at = Some(Instant::now());
        }
        if copied {
            ui.ctx().request_repaint_after(COPIED_FOR);
        }
    }

    /// The address the invite carries, if this computer has one to give.
    fn invite_ip(&self) -> Option<Ipv6Addr> {
        self.share
            .address
            .for_invite(self.prefs.get().invite_address)
    }

    /// Where viewers connect: the invite's address, else this computer.
    fn viewers_ip(&self) -> Ipv6Addr {
        self.invite_ip().unwrap_or(Ipv6Addr::LOCALHOST)
    }

    fn start_row(&mut self, ui: &mut Ui, t: &Strings) {
        if self.share.starting() {
            let dialog = matches!(self.share.sources, Some(Sources::Dialog));
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(18.0).color(theme::MUTED));
                ui.add_space(6.0);
                ui.label(if dialog {
                    t.starting_dialog
                } else {
                    t.starting
                });
                ui.add_space(12.0);
                if secondary_button(ui, t.cancel).clicked() {
                    self.share.stop();
                }
            });
            return;
        }
        let mut start = false;
        ui.horizontal(|ui| {
            let button = egui::Button::new(
                RichText::new(t.start)
                    .font(theme::semibold(15.0))
                    .color(Color32::WHITE),
            )
            .fill(theme::GREEN)
            .corner_radius(CornerRadius::same(10))
            .min_size(vec2(0.0, 46.0));
            start = ui.add(button).clicked();
            ui.add_space(10.0);
            let width = ui.available_width().min(380.0);
            ui.vertical(|ui| {
                ui.set_width(width);
                note(
                    ui,
                    &t.port_note.replace("{port}", &DEFAULT_PORT.to_string()),
                );
            });
        });
        if start {
            self.start_sharing();
        }
    }

    fn start_sharing(&mut self) {
        let token = match self.setup_token() {
            Ok(token) => token,
            // The field says why.
            Err(_) => return,
        };
        let prefs = self.prefs.get();
        let plan = Plan {
            choice: self.share.choice,
            preset: shown_preset(prefs.preset),
            frame_rate: prefs.frame_rate,
            audio: prefs.audio,
            token,
            name: self.user_name().to_owned(),
            port: DEFAULT_PORT,
            encoder: prefs.video_backend(),
        };
        self.share.start(plan);
    }

    // While sharing.

    fn live_view(&mut self, ui: &mut Ui, t: &Strings) {
        self.live_header(ui, t);
        let area = ui.available_rect_before_wrap();
        let panel = Rect::from_min_max(pos2(area.right() - PANEL_WIDTH, area.top()), area.max);
        let main = Rect::from_min_max(area.min, pos2(panel.left(), area.bottom()));
        ui.painter().rect_filled(panel, 0.0, theme::PANEL);
        let Some(sharing) = self.share.sharing_mut() else {
            return;
        };
        let figures = sharing.figures();
        let viewers = sharing.viewers();
        ui.scope_builder(UiBuilder::new().max_rect(panel), |ui| {
            side_panel(ui, t, &viewers, sharing);
        });
        ui.scope_builder(UiBuilder::new().max_rect(main), |ui| {
            ScrollArea::vertical()
                .id_salt("share_live")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    Frame::NONE
                        .inner_margin(Margin::symmetric(24, 20))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            self.live_main(ui, t, &figures);
                        });
                });
        });
        ui.allocate_rect(area, Sense::hover());
        self.confirm_monitor(ui, t);
    }

    /// Asks before a shared window gives way to a whole monitor.
    fn confirm_monitor(&mut self, ui: &mut Ui, t: &Strings) {
        if self.share.confirm.is_none() {
            return;
        }
        let mut answer = None;
        let modal = egui::Modal::new(egui::Id::unique("confirm_monitor"))
            .frame(
                Frame::NONE
                    .fill(theme::CARD)
                    .stroke(Stroke::new(1.0, theme::BORDER))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(22)),
            )
            .show(ui.ctx(), |ui| {
                ui.set_width(CONFIRM_WIDTH);
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.label(RichText::new(t.confirm_monitor_title).font(theme::semibold(16.0)));
                ui.add(
                    egui::Label::new(RichText::new(t.confirm_monitor_text).color(theme::MUTED))
                        .wrap(),
                );
                ui.add_space(10.0);
                right_row(ui, 36.0, |ui| {
                    if primary_button(ui, t.confirm_monitor, theme::ACCENT).clicked() {
                        answer = Some(true);
                    }
                    if secondary_button(ui, t.cancel).clicked() {
                        answer = Some(false);
                    }
                });
            });
        if modal.should_close() && answer.is_none() {
            answer = Some(false);
        }
        match answer {
            Some(true) => self.share.confirm_switch(),
            Some(false) => self.share.confirm = None,
            None => {}
        }
    }

    fn live_header(&mut self, ui: &mut Ui, t: &Strings) {
        let Some(sharing) = self.share.sharing() else {
            return;
        };
        let on_air = sharing.feed.running_for(Instant::now());
        let name = match (&sharing.shared.name, sharing.shared.kind) {
            (Some(name), _) => name.clone(),
            (None, CaptureSource::Monitor) => t.monitor.to_owned(),
            (None, CaptureSource::Window) => t.window.to_owned(),
        };
        let invite = sharing.invite(self.viewers_ip());
        let copied = self.copied_at.is_some_and(|at| at.elapsed() < COPIED_FOR);
        let mut copy = false;
        let mut stop = false;
        title_bar(ui, |ui| {
            live_pill(ui, &format!("{} · {}", t.live, clock_text(on_air)));
            ui.add_space(4.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                stop = primary_button(ui, t.stop, LEAVE).clicked();
                let label = if copied { t.copied } else { t.copy };
                copy = secondary_button(ui, label).clicked();
                ui.add_space(8.0);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let text = RichText::new(name).font(theme::semibold(14.0));
                    ui.add(egui::Label::new(text).truncate());
                });
            });
        });
        if copy {
            ui.ctx().copy_text(invite.to_text());
            self.copied_at = Some(Instant::now());
        }
        if copied {
            ui.ctx().request_repaint_after(COPIED_FOR);
        }
        if stop {
            self.share.stop();
        }
    }

    /// The preview, the figures and the quality.
    fn live_main(&mut self, ui: &mut Ui, t: &Strings, figures: &ShareFigures) {
        let no_address = self.invite_ip().is_none();
        let Some(sharing) = self.share.sharing() else {
            return;
        };
        ui.spacing_mut().item_spacing.y = 6.0;
        live_preview(ui, t, sharing.previewing);
        if sharing.shared.border {
            note(ui, t.border_note);
        }
        if no_address {
            warning(ui, t.no_address, None);
        }
        if sharing.switching.is_some() {
            let dialog = matches!(self.share.sources, Some(Sources::Dialog));
            let mut cancel = false;
            ui.add_space(4.0);
            row(ui, 36.0, |ui| {
                ui.add(egui::Spinner::new().size(16.0).color(theme::MUTED));
                ui.label(if dialog {
                    t.switching_dialog
                } else {
                    t.switching
                });
                ui.add_space(8.0);
                cancel = secondary_button(ui, t.cancel).clicked();
            });
            if cancel {
                self.share.cancel_switch();
            }
        }
        if let Some(notice) = &self.share.notice {
            ui.add_space(4.0);
            message_box(ui, &share_notice_text(t, notice), true);
        }
        let Some(sharing) = self.share.sharing() else {
            return;
        };
        ui.add_space(10.0);
        figure_tiles(ui, t, figures, sharing);
        ui.add_space(12.0);
        let (preset, rate) = sharing.feed.profile;
        let lowered_from = sharing.feed.lowered_from;
        let no_encoder = sharing.feed.no_encoder;
        let mut profile = match profile_choice(ui, (shown_preset(preset), rate), true) {
            (Some(p), _) => Some((p, rate)),
            (_, Some(r)) => Some((preset, r)),
            _ => None,
        };
        if let Some(from) = lowered_from {
            ui.add_space(8.0);
            let lowered = t.lowered.replace("{to}", &profile_text((preset, rate)));
            let text = format!("{lowered} {}", t.comes_back);
            let back = t.go_back.replace("{from}", &profile_text(from));
            if warning(ui, &text, Some(&back)) {
                profile = Some(from);
            }
        }
        if let Some(size) = no_encoder {
            ui.add_space(8.0);
            warning(ui, &t.no_encoder.replace("{size}", &size_text(size)), None);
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
}

/// The bar at the top of the main area, with what `add` puts in it.
fn title_bar(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    let (rect, _) = ui.allocate_exact_size(
        vec2(ui.available_width(), theme::HEADER_HEIGHT),
        Sense::hover(),
    );
    ui.painter().hline(
        rect.x_range(),
        rect.bottom() - 0.5,
        Stroke::new(1.0, theme::SIDEBAR),
    );
    let inner = Rect::from_min_max(rect.min + vec2(24.0, 0.0), rect.max - vec2(16.0, 0.0));
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::left_to_right(Align::Center)),
        |ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            add(ui);
        },
    );
}

/// A row `height` tall across the width, its content centred on it.
fn row(ui: &mut Ui, height: f32, add: impl FnOnce(&mut Ui)) {
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), height),
        Layout::left_to_right(Align::Center),
        add,
    );
}

/// The same, laid out from the right.
fn right_row(ui: &mut Ui, height: f32, add: impl FnOnce(&mut Ui)) {
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), height),
        Layout::right_to_left(Align::Center),
        add,
    );
}

fn card(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    Frame::NONE
        .fill(theme::CARD)
        .stroke(Stroke::new(1.0, theme::BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 8.0;
            add(ui);
        });
}

/// A small heading of the sidebar or the side panel.
fn section(ui: &mut Ui, text: &str) {
    ui.add_space(8.0);
    Frame::NONE
        .inner_margin(Margin::symmetric(8, 2))
        .show(ui, |ui| field_label(ui, text));
}

/// Muted text that wraps.
fn note(ui: &mut Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).size(12.5).color(theme::MUTED)).wrap());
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
        .inner_margin(Margin::same(4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                // In a right-to-left row the first button is placed last.
                let rtl = ui.layout().prefer_right_to_left();
                let order: Vec<&(T, &str)> = if rtl {
                    options.iter().rev().collect()
                } else {
                    options.iter().collect()
                };
                for &(value, label) in order {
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
                    let button = egui::Button::new(RichText::new(label).size(13.5).color(color))
                        .fill(fill)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(6))
                        .min_size(vec2(56.0, 30.0));
                    let response = ui.add_enabled(enabled, button);
                    if response.clicked() && !selected {
                        picked = Some(value);
                    }
                }
            });
        });
    picked
}

/// The preset and the frame rate pickers, side by side where they fit;
/// what was clicked in each.
fn profile_choice(
    ui: &mut Ui,
    (preset, rate): (Preset, FrameRate),
    enabled: bool,
) -> (Option<Preset>, Option<FrameRate>) {
    let mut picked = (None, None);
    let mut both = |ui: &mut Ui| {
        picked.0 = segmented(ui, preset, &presets(), enabled);
        picked.1 = segmented(ui, rate, &rates(), enabled);
    };
    if ui.available_width() >= SIDE_BY_SIDE {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            both(ui);
        });
    } else {
        both(ui);
    }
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

/// A warning with its icon, and a button at its end when `action` names
/// one; `true` when the button was clicked.
fn warning(ui: &mut Ui, text: &str, action: Option<&str>) -> bool {
    let mut clicked = false;
    Frame::NONE
        .fill(WARN_FILL)
        .stroke(Stroke::new(1.0, WARN_BORDER))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (icon, _) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
                warning_icon(ui.painter(), icon);
                ui.add_space(4.0);
                let button_width = action.map_or(0.0, |action| {
                    let text = ui.painter().layout_no_wrap(
                        action.to_owned(),
                        theme::semibold(13.0),
                        Color32::WHITE,
                    );
                    text.size().x + 2.0 * ui.spacing().button_padding.x + 16.0
                });
                let width = (ui.available_width() - button_width).max(80.0);
                ui.vertical(|ui| {
                    ui.set_width(width);
                    let text = RichText::new(text).size(13.0).color(WARN_TEXT);
                    ui.add(egui::Label::new(text).wrap());
                });
                if let Some(action) = action {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let button = egui::Button::new(
                            RichText::new(action)
                                .font(theme::semibold(13.0))
                                .color(Color32::WHITE),
                        )
                        .fill(WARN_BORDER)
                        .corner_radius(CornerRadius::same(6));
                        clicked = ui.add(button).clicked();
                    });
                }
            });
        });
    clicked
}

fn warning_icon(painter: &Painter, rect: Rect) {
    let p = |x: f32, y: f32| rect.min + vec2(x, y) * (rect.width() / 24.0);
    let stroke = Stroke::new(2.0 * rect.width() / 24.0, WARN_ICON);
    painter.add(egui::Shape::closed_line(
        vec![p(12.0, 3.0), p(2.0, 20.0), p(22.0, 20.0)],
        stroke,
    ));
    painter.line_segment([p(12.0, 10.0), p(12.0, 14.0)], stroke);
    painter.circle_filled(p(12.0, 17.0), 1.2 * rect.width() / 24.0, WARN_ICON);
}

/// The line under a listed monitor or window.
fn entry_detail(t: &Strings, entry: &SourceEntry) -> Option<String> {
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
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// A small drawing of a desktop (`Monitor`) or of a window, in `rect`.
fn screen_drawing(painter: &Painter, rect: Rect, kind: CaptureSource) {
    let at = |x0: f32, y0: f32, x1: f32, y1: f32| {
        Rect::from_min_max(
            rect.min + vec2(x0 * rect.width(), y0 * rect.height()),
            rect.min + vec2(x1 * rect.width(), y1 * rect.height()),
        )
    };
    let r = (rect.height() * 0.03).max(2.0);
    // Pieces that touch the edge are rounded like it, so no corner shows.
    let outer = (r * 2.0).round().clamp(1.0, 255.0) as u8;
    let top = CornerRadius {
        nw: outer,
        ne: outer,
        ..CornerRadius::ZERO
    };
    let bottom = CornerRadius {
        sw: outer,
        se: outer,
        ..CornerRadius::ZERO
    };
    match kind {
        CaptureSource::Monitor => {
            painter.rect_filled(rect, outer, DESK);
            painter.rect_filled(at(0.06, 0.10, 0.61, 0.80), r, DESK_WINDOW);
            painter.rect_filled(at(0.06, 0.10, 0.61, 0.18), r, DESK_TITLE);
            painter.rect_filled(at(0.66, 0.22, 0.94, 0.72), r, DESK_OTHER);
            painter.rect_filled(at(0.0, 0.91, 1.0, 1.0), bottom, DESK_BAR);
        }
        CaptureSource::Window => {
            painter.rect_filled(rect, outer, DESK_WINDOW);
            painter.rect_filled(at(0.0, 0.0, 1.0, 0.18), top, DESK_TITLE);
            for (y, w) in [(0.32, 0.55), (0.52, 0.72), (0.72, 0.40)] {
                painter.rect_filled(at(0.10, y, 0.10 + w, y + 0.09), r * 0.5, DESK_TEXT);
            }
        }
    }
    painter.rect_stroke(
        rect,
        outer,
        Stroke::new(1.0, theme::BORDER),
        egui::StrokeKind::Inside,
    );
}

/// A row of the sidebar's source list: a thumbnail, the name and a line
/// under it.
fn source_row(
    ui: &mut Ui,
    kind: CaptureSource,
    picture: Option<&egui::TextureHandle>,
    title: &str,
    sub: Option<&str>,
    selected: bool,
    enabled: bool,
) -> egui::Response {
    let height = THUMB.y + 16.0;
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), height), sense);
    let fill = if selected {
        theme::HOVER
    } else if enabled && response.hovered() {
        theme::CARD
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(rect, 6.0, fill);
    let thumb = Rect::from_min_size(rect.min + vec2(8.0, 8.0), THUMB);
    match picture {
        Some(texture) => thumbnail(ui, thumb, texture),
        None => screen_drawing(ui.painter(), thumb, kind),
    }
    let color = if selected || enabled {
        theme::TEXT
    } else {
        theme::MUTED
    };
    let painter = ui.painter_at(rect.shrink2(vec2(6.0, 0.0)));
    let x = thumb.right() + 10.0;
    let title_y = if sub.is_some() {
        rect.center().y - 8.0
    } else {
        rect.center().y
    };
    painter.text(
        pos2(x, title_y),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(14.0),
        color,
    );
    if let Some(sub) = sub {
        painter.text(
            pos2(x, rect.center().y + 9.0),
            Align2::LEFT_CENTER,
            sub,
            FontId::proportional(12.0),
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

/// A source's picture in `rect`, its shape kept, on a dark ground.
fn thumbnail(ui: &Ui, rect: Rect, texture: &egui::TextureHandle) {
    ui.painter().rect_filled(rect, THUMB_RADIUS, DESK);
    let size = texture.resolution_vec2();
    let scale = (rect.width() / size.x).min(rect.height() / size.y);
    let shown = Rect::from_center_size(rect.center(), size * scale);
    egui::Image::new(texture)
        .corner_radius(THUMB_RADIUS)
        .paint_at(ui, shown);
}

/// The preview's frame before the start: a drawing of the source, its name,
/// and a note under it. `width` wide, 16:9.
///
/// `live`: the preview capture has a picture (Windows), drawn in place of
/// the drawing. `with_note`: say the preview comes with the start (Linux).
fn setup_preview(
    ui: &mut Ui,
    t: &Strings,
    kind: CaptureSource,
    name: &str,
    width: f32,
    live: bool,
    with_note: bool,
) {
    ui.vertical(|ui| {
        ui.set_width(width);
        let size = vec2(width, width * 9.0 / 16.0);
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        if live {
            ui.painter().rect_filled(rect, 10.0, Color32::BLACK);
            ui.painter()
                .add(video::shape(rect.shrink(1.0), Layer::Preview));
            round_corners(ui.painter(), rect, 10.0, theme::MAIN);
            ui.painter().rect_stroke(
                rect,
                10.0,
                Stroke::new(1.0, theme::BORDER),
                egui::StrokeKind::Inside,
            );
        } else {
            screen_drawing(ui.painter(), rect, kind);
        }
        badge(ui, rect.min + vec2(10.0, 10.0), name, rect.width() - 20.0);
        if with_note {
            note(ui, t.preview_note);
        }
    });
}

/// Paints `color` over the four corners of `rect` outside a rounding of
/// `radius`: the video is drawn square by the GPU, so its corners would
/// stick out of the rounded frame. The frame's stroke, drawn after, covers
/// the seam.
fn round_corners(painter: &egui::Painter, rect: Rect, radius: f32, color: Color32) {
    const STEPS: usize = 8;
    let mut mesh = egui::Mesh::default();
    let corners = [
        (rect.left_top(), vec2(radius, radius), std::f32::consts::PI),
        (
            rect.right_top(),
            vec2(-radius, radius),
            1.5 * std::f32::consts::PI,
        ),
        (rect.right_bottom(), vec2(-radius, -radius), 0.0),
        (
            rect.left_bottom(),
            vec2(radius, -radius),
            0.5 * std::f32::consts::PI,
        ),
    ];
    for (corner, to_centre, start) in corners {
        let centre = corner + to_centre;
        let tip = mesh.vertices.len() as u32;
        mesh.colored_vertex(corner, color);
        for step in 0..=STEPS {
            let angle = start + std::f32::consts::FRAC_PI_2 * step as f32 / STEPS as f32;
            mesh.colored_vertex(centre + radius * vec2(angle.cos(), angle.sin()), color);
        }
        for step in 0..STEPS as u32 {
            mesh.add_triangle(tip, tip + 1 + step, tip + 2 + step);
        }
    }
    painter.add(mesh);
}

/// A dark label over a picture, at `at`, at most `max` wide.
fn badge(ui: &Ui, at: egui::Pos2, text: &str, max: f32) {
    let galley = ui.painter().layout(
        text.to_owned(),
        FontId::proportional(12.0),
        theme::TEXT,
        max - 16.0,
    );
    let rect = Rect::from_min_size(at, galley.size() + vec2(16.0, 8.0));
    ui.painter()
        .rect_filled(rect, 6.0, Color32::from_black_alpha(150));
    ui.painter()
        .galley(rect.min + vec2(8.0, 4.0), galley, theme::TEXT);
}

/// The green `Live · 1:23` label of the header.
fn live_pill(ui: &mut Ui, text: &str) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_uppercase(), theme::semibold(12.0), LIVE_TEXT);
    let size = galley.size() + vec2(34.0, 8.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect_filled(rect, 12.0, LIVE_FILL);
    ui.painter()
        .circle_filled(rect.left_center() + vec2(14.0, 0.0), 4.0, theme::LIVE);
    ui.painter()
        .galley(rect.min + vec2(24.0, 4.0), galley, LIVE_TEXT);
}

/// What is sent, as large as the column allows, 16:9.
fn live_preview(ui: &mut Ui, t: &Strings, previewing: bool) {
    let width = ui.available_width();
    let height = (width * 9.0 / 16.0).min(LIVE_PREVIEW_HEIGHT);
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
    round_corners(ui.painter(), rect, 10.0, theme::MAIN);
    ui.painter().rect_stroke(
        rect,
        10.0,
        Stroke::new(1.0, theme::BORDER),
        egui::StrokeKind::Inside,
    );
    badge(
        ui,
        rect.min + vec2(12.0, 12.0),
        t.preview_badge,
        rect.width() - 24.0,
    );
}

/// Profile, bitrate, encoder and audio.
fn figure_tiles(ui: &mut Ui, t: &Strings, figures: &ShareFigures, sharing: &Sharing) {
    let profile = sharing.feed.profile;
    let sent = figures
        .sent_fps
        .map(|fps| t.sent_fps.replace("{fps}", &format!("{fps:.0}")));
    let bitrate = figures
        .mbits
        .map_or("–".to_owned(), |m| format!("{m:.1} Mbit/s"));
    let target = format!("{} {:.1} Mbit/s", t.stat_target, figures.target_mbits);
    let encoder = figures.encoder.map_or("–".to_owned(), |b| b.to_string());
    let (audio, why) = audio_text(t, sharing.audio.as_ref());
    let tiles: [(&str, String, Option<String>); 4] = [
        (t.profile, profile_text(profile), sent),
        (t.stat_bitrate, bitrate, Some(target)),
        (t.stat_encoder, encoder, None),
        (t.stat_audio, audio, why),
    ];
    ui.columns(tiles.len(), |cols| {
        for (col, (label, value, sub)) in cols.iter_mut().zip(tiles) {
            Frame::NONE
                .fill(theme::CARD)
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(12, 10))
                .show(col, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(RichText::new(label).size(12.0).color(theme::MUTED));
                    let value = RichText::new(value).font(theme::semibold(14.0));
                    ui.add(egui::Label::new(value).truncate());
                    if let Some(sub) = sub {
                        let sub = RichText::new(sub).size(11.5).color(theme::MUTED);
                        ui.add(egui::Label::new(sub).truncate());
                    }
                });
        }
    });
}

/// The panel on the right while sharing: the viewers, then the activity.
fn side_panel(ui: &mut Ui, t: &Strings, viewers: &[ViewerRow], sharing: &Sharing) {
    ScrollArea::vertical()
        .id_salt("share_panel")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            Frame::NONE
                .inner_margin(Margin::symmetric(8, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 2.0;
                    section(ui, &format!("{} — {}", t.stat_viewers, viewers.len()));
                    if viewers.is_empty() {
                        Frame::NONE
                            .inner_margin(Margin::symmetric(8, 4))
                            .show(ui, |ui| note(ui, t.viewers_none));
                    }
                    for viewer in viewers {
                        viewer_row(ui, t, viewer);
                    }
                    ui.add_space(14.0);
                    section(ui, t.activity);
                    if sharing.feed.activity.is_empty() {
                        Frame::NONE
                            .inner_margin(Margin::symmetric(8, 4))
                            .show(ui, |ui| note(ui, t.nothing_yet));
                    }
                    // Newest first.
                    for line in sharing.feed.activity.iter().rev() {
                        Frame::NONE
                            .inner_margin(Margin::symmetric(8, 3))
                            .show(ui, |ui| {
                                let mut job = egui::text::LayoutJob::default();
                                let format = |color| egui::TextFormat {
                                    font_id: FontId::proportional(12.0),
                                    color,
                                    ..Default::default()
                                };
                                job.append(&clock_text(line.at), 0.0, format(theme::TEXT));
                                job.append(
                                    &activity_text(t, &line.what),
                                    6.0,
                                    format(theme::MUTED),
                                );
                                ui.add(egui::Label::new(job).wrap());
                            });
                    }
                });
        });
}

/// A viewer: avatar, name, round trip and loss, and signal bars.
fn viewer_row(ui: &mut Ui, t: &Strings, viewer: &ViewerRow) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 48.0), Sense::hover());
    let painter = ui.painter_at(rect);
    let center = rect.left_center() + vec2(24.0, 0.0);
    painter.circle_filled(center, 16.0, avatar_color(&viewer.name));
    let initial: String = viewer
        .name
        .chars()
        .next()
        .map_or("?".into(), |c| c.to_uppercase().collect());
    painter.text(
        center,
        Align2::CENTER_CENTER,
        initial,
        theme::semibold(14.0),
        Color32::WHITE,
    );
    let x = rect.left() + 50.0;
    let text_clip = painter.with_clip_rect(Rect::from_min_max(
        pos2(x, rect.top()),
        pos2(rect.right() - 26.0, rect.bottom()),
    ));
    text_clip.text(
        pos2(x, rect.center().y - 8.0),
        Align2::LEFT_CENTER,
        &viewer.name,
        FontId::proportional(14.0),
        theme::TEXT,
    );
    let figures = if viewer.joining {
        t.joining.to_owned()
    } else {
        let loss = viewer.loss.map_or("–".to_owned(), |l| format!("{l:.1}%"));
        format!("{:.0} ms · {loss}", viewer.rtt.as_secs_f64() * 1000.0)
    };
    text_clip.text(
        pos2(x, rect.center().y + 9.0),
        Align2::LEFT_CENTER,
        figures,
        FontId::proportional(12.0),
        theme::MUTED,
    );
    if !viewer.joining {
        signal_bars(
            &painter,
            rect.right_center() - vec2(18.0, 0.0),
            viewer.signal(),
        );
    }
}

/// Three bars, lit by how good the path is, ending left of `right`.
fn signal_bars(painter: &Painter, right: egui::Pos2, signal: Signal) {
    let (lit, color) = match signal {
        Signal::Good => (3, theme::LIVE),
        Signal::Fair => (2, WARN_ICON),
        Signal::Poor => (1, BAR_POOR),
    };
    let bottom = right.y + 7.0;
    for (i, height) in [5.0, 9.0, 14.0].into_iter().enumerate() {
        let x = right.x - 12.0 + i as f32 * 5.0;
        let bar = Rect::from_min_max(pos2(x, bottom - height), pos2(x + 3.0, bottom));
        let fill = if i < lit { color } else { BAR_OFF };
        painter.rect_filled(bar, 1.0, fill);
    }
}

/// The same colour for the same name, from a few.
fn avatar_color(name: &str) -> Color32 {
    let sum = name.bytes().fold(0usize, |s, b| {
        s.wrapping_mul(31).wrapping_add(usize::from(b))
    });
    AVATARS[sum % AVATARS.len()]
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
        Happened::Raised { to, .. } => t.raised.replace("{to}", &profile_text(*to)),
        Happened::NoEncoder(size) => t.no_encoder.replace("{size}", &size_text(*size)),
        Happened::Switched(kind, name) => {
            let source = name.as_deref().unwrap_or(match kind {
                CaptureSource::Monitor => t.monitor,
                CaptureSource::Window => t.window,
            });
            t.switched.replace("{source}", source)
        }
    }
}

/// A share notice in the interface's language (the system's own text of
/// an error goes to the standard error).
pub(super) fn share_notice_text(t: &Strings, notice: &ShareNotice) -> String {
    match notice {
        ShareNotice::NeedsPipeWire => t.err_needs_pipewire.into(),
        ShareNotice::SourceGone => t.err_source_gone.into(),
        ShareNotice::CaptureFailed => t.err_capture.into(),
        ShareNotice::PortInUse(port) => t.err_port_in_use.replace("{port}", &port.to_string()),
        ShareNotice::Failed => t.err_share_failed.into(),
        ShareNotice::CaptureEnded => t.capture_ended.into(),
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
            let raised = Happened::Raised {
                from: (Preset::P1080, FrameRate::Fps60),
                to: (Preset::P1440, FrameRate::Fps60),
            };
            assert!(activity_text(t, &raised).contains("1440p 60 fps"));
            assert_ne!(activity_text(t, &raised), activity_text(t, &lowered));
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
        let text = share_notice_text(t, &ShareNotice::PortInUse(47600));
        assert!(text.contains("47600"), "{text}");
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
