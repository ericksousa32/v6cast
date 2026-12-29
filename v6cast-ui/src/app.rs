//! The application's state and its interface, independent of the window: the
//! navigation rail, the sidebar, the main area and the settings panel over
//! them.

mod recent_view;
mod settings_view;
mod share_view;
mod watch_view;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use egui::{
    vec2, Align, Align2, CentralPanel, Color32, CornerRadius, FontId, Frame, Layout, Margin, Panel,
    RichText, Sense, Stroke, Ui,
};

use crate::i18n::{Lang, Strings};
use crate::icons::{self, Icon};
use crate::prefs::Store;
use crate::recent::{KeyStore, Recents};
use crate::share::{Share, ThumbKey};
use crate::sounds::{Cue, Sounds};
use crate::theme;
use crate::watch::{Controls, Notify, Watch};
use v6cast_runtime::Picture;

/// The screen shown in the main area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Home,
    Share,
    Watch,
}

/// The longest the program waits for its last sound as it closes.
const LAST_SOUND_WAIT: Duration = Duration::from_millis(1500);

/// The application: what is shown, and the user's saved choices.
pub struct App {
    screen: Screen,
    prefs: Store,
    /// The language when the user has not picked one.
    system_lang: Lang,
    /// The name when the user has not set one.
    login_name: String,
    watch: Watch,
    share: Share,
    /// When the invite was last copied, to say so for a moment.
    copied_at: Option<Instant>,
    /// The source list's thumbnails on the GPU, with the version each
    /// shows.
    thumb_textures: HashMap<ThumbKey, (u64, egui::TextureHandle)>,
    /// The fixed token as typed, kept while it is not long enough.
    token_draft: Option<String>,
    /// When the controls over the picture hide.
    controls: Controls,
    /// The volume slider shows next to the mute button.
    volume_open: bool,
    /// The pointer rests on the control bar: it stays.
    bar_held: bool,
    sounds: Sounds,
    /// The settings panel covers the window.
    settings_open: bool,
    /// The hosts the user chose to remember.
    recents: Recents,
    /// The sidebar, folded away while a session runs, was brought back.
    sidebar_open: bool,
    /// A session ran at the last frame.
    was_live: bool,
}

impl App {
    /// `notify` wakes the window from the threads of a session.
    pub fn new(prefs: Store, system_lang: Lang, login_name: String, notify: Notify) -> Self {
        let name = prefs
            .get()
            .name
            .clone()
            .unwrap_or_else(|| login_name.clone());
        // The key lives beside a preferences file; preferences in memory
        // (tests) keep it in memory too.
        let keys = if prefs.path().is_some() {
            KeyStore::for_user()
        } else {
            KeyStore::Memory(None)
        };
        let recents = Recents::open(&prefs.get().recent, keys);
        Self {
            screen: Screen::Home,
            prefs,
            system_lang,
            login_name,
            watch: Watch::new(name, notify.clone()),
            share: Share::new(notify),
            copied_at: None,
            thumb_textures: HashMap::new(),
            token_draft: None,
            controls: Controls::new(Instant::now()),
            volume_open: false,
            bar_held: false,
            sounds: Sounds::new(),
            settings_open: false,
            recents,
            sidebar_open: false,
            was_live: false,
        }
    }

    /// Takes a picture of session number `generation`: `true` when it
    /// belongs to the session being watched and must be drawn.
    pub fn on_picture(&mut self, generation: u64, picture: &Picture) -> bool {
        self.watch.on_picture(generation, picture)
    }

    /// Takes a preview picture of share number `generation`: `true` when it
    /// belongs to the session being shared and must be drawn.
    pub fn on_preview(&mut self, generation: u64) -> bool {
        self.share.on_preview(generation)
    }

    /// Whether the pictures on the GPU belong to sessions that are over and
    /// must be forgotten: the watched host's, then the preview. Asked once
    /// per frame.
    pub fn take_video_reset(&mut self) -> (bool, bool) {
        (
            self.watch.take_video_reset(),
            self.share.take_preview_reset(),
        )
    }

    /// Ends what runs as the window closes: the session being watched and
    /// the one being shared, side by side, each waiting for its peers to be
    /// told.
    ///
    /// Leaving a session sounds as the window goes, and the program waits
    /// for that sound (a second at most) before it ends.
    pub fn shutdown(&mut self) {
        let leaving = self.is_sharing() || self.is_watching();
        if leaving {
            self.sounds.play(Cue::Left);
        }
        let (watch, share) = (&mut self.watch, &mut self.share);
        std::thread::scope(|scope| {
            scope.spawn(|| share.shutdown());
            watch.shutdown();
        });
        self.watch.take_cues();
        self.share.take_cues();
        if leaving {
            self.sounds.wait_quiet(LAST_SOUND_WAIT);
        }
    }

    /// Moves the sessions on and plays what they cue. Called before each
    /// frame, and by the window between frames ([`App::ticks`]): a
    /// minimised window draws no frames, and a viewer joining should still
    /// be heard.
    pub fn tick(&mut self) {
        self.watch.poll();
        self.share.poll();
        self.follow_outcomes();
        let echoes = self.share.echoes();
        if let Some(watching) = self.watch.watching_mut() {
            watching.guard_echo(echoes);
        }
        for cue in self
            .watch
            .take_cues()
            .into_iter()
            .chain(self.share.take_cues())
        {
            self.sounds.play(cue);
        }
    }

    /// Whether [`App::tick`] has something to follow: a session runs or
    /// starts.
    pub fn ticks(&self) -> bool {
        self.is_sharing() || self.is_watching() || self.share.starting() || self.watch.connecting()
    }

    /// Whether this computer is sharing.
    pub fn is_sharing(&self) -> bool {
        self.share.sharing().is_some()
    }

    /// Whether a session is being watched.
    pub fn is_watching(&self) -> bool {
        self.watch.watching().is_some()
    }

    pub fn screen(&self) -> Screen {
        self.screen
    }

    pub fn lang(&self) -> Lang {
        self.prefs.get().lang.unwrap_or(self.system_lang)
    }

    /// The name viewers see: the one set in the app, else the login name.
    pub fn user_name(&self) -> &str {
        self.prefs.get().name.as_deref().unwrap_or(&self.login_name)
    }

    pub fn show(&mut self, screen: Screen) {
        self.screen = screen;
    }

    /// Switches to the other language and remembers the choice.
    pub fn switch_lang(&mut self) {
        self.prefs.get_mut().lang = Some(self.lang().other());
    }

    pub fn prefs(&self) -> &Store {
        &self.prefs
    }

    /// Writes the preferences file if a choice changed.
    pub fn save_prefs(&mut self) {
        self.prefs.save();
    }

    /// Draws the whole interface for one frame.
    pub fn ui(&mut self, ui: &mut Ui) {
        let t = self.lang().strings();
        self.tick();
        let fullscreen = watch_view::is_fullscreen(ui.ctx());
        let on_view = self.share_on_view(fullscreen);
        let minimized = ui.ctx().input(|i| i.viewport().minimized == Some(true));
        if let Some(after) = self
            .share
            .keep_setup_preview(on_view && !minimized, Instant::now())
        {
            ui.ctx().request_repaint_after(after);
        }
        if let Some(sharing) = self.share.sharing() {
            sharing.want_preview(on_view);
            // The figures and the viewers' list move on by themselves.
            ui.ctx().request_repaint_after(share_view::FIGURES_EVERY);
        }
        if fullscreen && self.is_watching() {
            // The picture alone, over the whole screen.
            self.settings_open = false;
            CentralPanel::default()
                .frame(Frame::NONE.fill(Color32::BLACK))
                .show(ui, |ui| self.watch_screen(ui, t));
            return;
        }
        if fullscreen {
            // The session ended in full screen.
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        Panel::left("rail")
            .exact_size(theme::RAIL_WIDTH)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                Frame::NONE
                    .fill(theme::RAIL)
                    .inner_margin(Margin::symmetric(12, 14)),
            )
            .show(ui, |ui| self.rail(ui, t));
        if self.sidebar_shown() {
            Panel::left("sidebar")
                .exact_size(theme::SIDEBAR_WIDTH)
                .resizable(false)
                .show_separator_line(false)
                .frame(Frame::NONE.fill(theme::SIDEBAR))
                .show(ui, |ui| self.sidebar(ui, t));
        }
        let main = CentralPanel::default()
            .frame(Frame::NONE.fill(theme::MAIN))
            .show(ui, |ui| match self.screen {
                Screen::Home => self.home(ui, t),
                Screen::Share => self.share_screen(ui, t),
                Screen::Watch => self.watch_screen(ui, t),
            })
            .response
            .rect;
        let ctx = ui.ctx().clone();
        if self.sidebar_folds() {
            self.sidebar_tab(&ctx, t, main);
        }
        self.settings_panel(&ctx, t);
    }

    fn rail(&mut self, ui: &mut Ui, t: &Strings) {
        ui.spacing_mut().item_spacing = vec2(0.0, 10.0);
        ui.with_layout(Layout::top_down(Align::Center), |ui| {
            logo(ui);
            let (line, _) = ui.allocate_exact_size(vec2(32.0, 2.0), Sense::hover());
            ui.painter().rect_filled(line, 1.0, theme::CARD);
            for (screen, icon, label) in [
                (Screen::Home, Icon::Home, t.home),
                (Screen::Share, Icon::Share, t.share),
                (Screen::Watch, Icon::Watch, t.watch),
            ] {
                if rail_button(ui, icon, label, self.screen == screen).clicked() {
                    self.screen = screen;
                }
            }
        });
        ui.with_layout(Layout::bottom_up(Align::Center), |ui| {
            let (rect, response) = ui.allocate_exact_size(vec2(48.0, 32.0), Sense::click());
            let fill = if response.hovered() {
                theme::HOVER
            } else {
                theme::RAIL_BUTTON
            };
            ui.painter().rect_filled(rect, 10.0, fill);
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                self.lang().short(),
                FontId::proportional(12.0),
                theme::TEXT,
            );
            if response.on_hover_text(t.language).clicked() {
                self.switch_lang();
            }
        });
    }

    fn sidebar(&mut self, ui: &mut Ui, t: &Strings) {
        let title = match self.screen {
            Screen::Share => t.source,
            Screen::Home | Screen::Watch => t.recent,
        };
        Panel::top("sidebar_title")
            .exact_size(theme::HEADER_HEIGHT)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                Frame::NONE
                    .inner_margin(Margin::symmetric(16, 0))
                    .stroke(Stroke::NONE),
            )
            .show(ui, |ui| {
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.label(RichText::new(title).font(theme::semibold(15.0)));
                });
            });
        Panel::bottom("user_panel")
            .exact_size(theme::HEADER_HEIGHT)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                Frame::NONE
                    .fill(theme::USER_PANEL)
                    .inner_margin(Margin::symmetric(10, 0)),
            )
            .show(ui, |ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let (gear, _) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
                    if settings_view::icon_button(ui, gear, Icon::Settings, t.settings).clicked() {
                        self.open_settings();
                    }
                    ui.add_space(4.0);
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        let name = self.user_name().to_owned();
                        let live = self.is_watching() || self.is_sharing();
                        avatar(ui, &name, live);
                        ui.add_space(10.0);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            ui.add_space(10.0);
                            let name = RichText::new(&name).font(theme::semibold(13.0));
                            ui.add(egui::Label::new(name).truncate());
                            let status = if self.is_sharing() {
                                t.sharing
                            } else if self.is_watching() {
                                t.watching
                            } else {
                                t.idle
                            };
                            ui.label(RichText::new(status).size(12.0).color(theme::MUTED));
                        });
                    });
                });
            });
        CentralPanel::default()
            .frame(Frame::NONE.inner_margin(Margin::symmetric(16, 12)))
            .show(ui, |ui| match self.screen {
                Screen::Share => self.share_sources(ui, t),
                Screen::Home | Screen::Watch => self.recent_list(ui, t),
            });
    }

    fn home(&mut self, ui: &mut Ui, t: &Strings) {
        let card_width = 300.0;
        let gap = 16.0;
        let content_height = 260.0;
        ui.add_space(((ui.available_height() - content_height) / 2.0).max(24.0));
        ui.vertical_centered(|ui| {
            ui.label(RichText::new(t.welcome).font(theme::semibold(30.0)));
            ui.add_space(6.0);
            ui.label(RichText::new(t.welcome_sub).size(15.0).color(theme::MUTED));
            ui.add_space(28.0);
            let row = 2.0 * card_width + gap;
            let left = ((ui.available_width() - row) / 2.0).max(0.0);
            ui.horizontal(|ui| {
                ui.add_space(left);
                ui.spacing_mut().item_spacing.x = gap;
                let cards = [
                    (
                        Screen::Share,
                        Icon::Share,
                        theme::ACCENT,
                        t.share_card,
                        t.share_card_sub,
                    ),
                    (
                        Screen::Watch,
                        Icon::Watch,
                        theme::GREEN,
                        t.watch_card,
                        t.watch_card_sub,
                    ),
                ];
                for (screen, icon, color, title, sub) in cards {
                    if action_card(ui, card_width, icon, color, title, sub).clicked() {
                        self.screen = screen;
                    }
                }
            });
        });
    }
}

/// The title bar at the top of the main area.
fn header(ui: &mut Ui, title: &str) {
    let (rect, _) = ui.allocate_exact_size(
        vec2(ui.available_width(), theme::HEADER_HEIGHT),
        Sense::hover(),
    );
    ui.painter().text(
        rect.left_center() + vec2(24.0, 0.0),
        Align2::LEFT_CENTER,
        title,
        theme::semibold(15.0),
        theme::TEXT,
    );
    ui.painter().hline(
        rect.x_range(),
        rect.bottom() - 0.5,
        Stroke::new(1.0, theme::SIDEBAR),
    );
}

fn logo(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(48.0, 48.0), Sense::hover());
    crate::logo::paint_badge(ui.painter(), rect);
}

/// A square button of the rail, with its label as a tooltip.
fn rail_button(ui: &mut Ui, icon: Icon, label: &str, selected: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(vec2(48.0, 48.0), Sense::click());
    let fill = if selected {
        theme::ACCENT
    } else if response.hovered() {
        theme::HOVER
    } else {
        theme::RAIL_BUTTON
    };
    ui.painter().rect_filled(rect, 16.0, fill);
    icons::paint(ui.painter(), rect, 22.0, icon, theme::TEXT);
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, label));
    response.on_hover_text(label)
}

/// A large clickable card: icon, title and a line under it.
fn action_card(
    ui: &mut Ui,
    width: f32,
    icon: Icon,
    color: Color32,
    title: &str,
    sub: &str,
) -> egui::Response {
    let response = Frame::NONE
        .fill(theme::CARD)
        .stroke(Stroke::new(1.0, theme::BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(24))
        .show(ui, |ui| {
            ui.set_width(width - 48.0);
            ui.set_min_height(140.0);
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                let (rect, _) = ui.allocate_exact_size(vec2(44.0, 44.0), Sense::hover());
                ui.painter().rect_filled(rect, 12.0, color);
                icons::paint(ui.painter(), rect, 22.0, icon, Color32::WHITE);
                ui.add_space(10.0);
                ui.label(RichText::new(title).font(theme::semibold(17.0)));
                ui.add_space(4.0);
                ui.label(RichText::new(sub).color(theme::MUTED));
            });
        })
        .response;
    let response = response.interact(Sense::click());
    if response.hovered() {
        ui.painter().rect_stroke(
            response.rect,
            12.0,
            Stroke::new(1.0, theme::MUTED),
            egui::StrokeKind::Inside,
        );
    }
    response
}

/// The user's initial in a circle, with a green dot while watching or
/// sharing.
fn avatar(ui: &mut Ui, name: &str, live: bool) {
    let (rect, _) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::hover());
    let initial: String = name
        .chars()
        .next()
        .map_or("?".into(), |c| c.to_uppercase().collect());
    ui.painter()
        .circle_filled(rect.center(), 16.0, theme::AVATAR);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        initial,
        theme::semibold(14.0),
        Color32::WHITE,
    );
    let dot = rect.right_bottom() - vec2(4.0, 4.0);
    ui.painter().circle_filled(dot, 7.0, theme::USER_PANEL);
    let color = if live { theme::LIVE } else { theme::IDLE_DOT };
    ui.painter().circle_filled(dot, 4.5, color);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::Prefs;

    fn app(lang: Option<Lang>, login: &str) -> App {
        let prefs = Prefs {
            lang,
            ..Prefs::default()
        };
        App::new(Store::in_memory(prefs), Lang::En, login.into(), quiet())
    }

    fn quiet() -> Notify {
        std::sync::Arc::new(|_| {})
    }

    #[test]
    fn a_saved_name_wins_over_the_login_name() {
        let prefs = Prefs {
            name: Some("Ana".into()),
            ..Prefs::default()
        };
        let app = App::new(Store::in_memory(prefs), Lang::En, "alex".into(), quiet());
        assert_eq!(app.user_name(), "Ana");
        assert_eq!(super::tests::app(None, "alex").user_name(), "alex");
    }

    /// Runs `frames` frames of the interface on a 1100 x 700 window.
    fn run(app: &mut App, frames: usize) -> egui::FullOutput {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut out = None;
        for _ in 0..frames {
            out = Some(frame(&ctx, app, Vec::new()));
        }
        out.unwrap()
    }

    /// One frame of the interface on a 1100 x 700 window, with `events`.
    fn frame(ctx: &egui::Context, app: &mut App, events: Vec<egui::Event>) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                vec2(1100.0, 700.0),
            )),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| app.ui(ui));
        // No GPU here: the textures are not uploaded.
        out.textures_delta.clear();
        out
    }

    /// The events of a click at `at`: the pointer moves there, presses and
    /// lets go.
    fn click(at: egui::Pos2) -> Vec<egui::Event> {
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        vec![egui::Event::PointerMoved(at), button(true), button(false)]
    }

    fn key(key: egui::Key) -> Vec<egui::Event> {
        [true, false]
            .map(|pressed| egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            })
            .into()
    }

    /// Where the widget named `label` was drawn, from the frame's
    /// accessibility tree.
    fn widget_at(ctx: &egui::Context, out: &egui::FullOutput, label: &str) -> egui::Pos2 {
        let update = out
            .platform_output
            .accesskit_update
            .as_ref()
            .expect("accessibility is on");
        let node = update
            .nodes
            .iter()
            .map(|(_, node)| node)
            .find(|node| node.label() == Some(label))
            .unwrap_or_else(|| panic!("no widget named {label:?}"));
        let b = node.bounds().expect("the widget has bounds");
        let scale = ctx.pixels_per_point();
        egui::pos2(
            ((b.x0 + b.x1) / 2.0) as f32 / scale,
            ((b.y0 + b.y1) / 2.0) as f32 / scale,
        )
    }

    #[test]
    fn the_gear_opens_the_settings_where_the_switch_turns_the_gpu_off() {
        let mut app = app(Some(Lang::En), "alex");
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        ctx.enable_accesskit();
        let t = Lang::En.strings();
        let out = frame(&ctx, &mut app, Vec::new());
        let gear = widget_at(&ctx, &out, t.settings);
        frame(&ctx, &mut app, click(gear));
        assert!(app.settings_open(), "the gear opens the panel");
        assert!(app.prefs().get().hardware_acceleration, "on by default");

        let out = frame(&ctx, &mut app, Vec::new());
        let switch = widget_at(&ctx, &out, t.hardware_acceleration);
        frame(&ctx, &mut app, click(switch));
        assert!(!app.prefs().get().hardware_acceleration, "turned off");
        assert_eq!(
            app.prefs().get().video_backend(),
            v6cast_media::codec::BackendPreference::SoftwareOnly
        );
        assert!(app.settings_open(), "a click inside keeps it open");

        frame(&ctx, &mut app, key(egui::Key::Escape));
        assert!(!app.settings_open(), "Esc closes it");

        app.open_settings();
        let out = frame(&ctx, &mut app, Vec::new());
        let close = widget_at(&ctx, &out, t.close);
        frame(&ctx, &mut app, click(close));
        assert!(!app.settings_open(), "the close button closes it");

        app.open_settings();
        frame(&ctx, &mut app, Vec::new());
        frame(&ctx, &mut app, click(egui::pos2(8.0, 8.0)));
        assert!(!app.settings_open(), "a click outside closes it");
        assert!(
            !app.prefs().get().hardware_acceleration,
            "closing keeps the choice"
        );
    }

    #[test]
    fn the_settings_panel_fits_the_window_in_both_languages() {
        use crate::share::Phase;
        for lang in [Lang::En, Lang::Pt] {
            for live in [false, true] {
                let mut app = app(Some(lang), "alex");
                if live {
                    app.share.phase = Phase::Sharing(Box::new(offline_sharing()));
                }
                app.open_settings();
                let out = run(&mut app, 3);
                assert!(app.settings_open());
                let edge = right_edge(&out);
                assert!(edge <= 1101.0, "{lang:?} live={live}: drawn up to x={edge}");
            }
        }
    }

    #[test]
    fn every_screen_draws_in_both_languages() {
        for lang in [Lang::En, Lang::Pt] {
            for screen in [Screen::Home, Screen::Share, Screen::Watch] {
                let mut app = app(Some(lang), "alex");
                app.show(screen);
                let out = run(&mut app, 2);
                assert!(!out.shapes.is_empty(), "{lang:?} {screen:?} drew nothing");
                assert_eq!(app.screen(), screen, "drawing changed the screen");
            }
        }
    }

    #[test]
    fn the_language_button_switches_the_language() {
        let mut app = app(None, "alex");
        assert_eq!(app.lang(), Lang::En, "the system's language");
        app.switch_lang();
        assert_eq!(app.lang(), Lang::Pt);
        assert_eq!(app.prefs().get().lang, Some(Lang::Pt), "remembered");
        app.switch_lang();
        assert_eq!(app.lang(), Lang::En);
    }

    /// A share with nothing behind it, as the screen shows one.
    fn offline_sharing() -> crate::share::Sharing {
        use crate::share::{Choice, Plan, Shared, Sharing};
        use v6cast_media::audio::{AudioPlan, SilentReason};
        use v6cast_media::capture::CaptureSource;
        let plan = Plan {
            choice: Choice::default(),
            preset: v6cast_protocol::Preset::P1080,
            frame_rate: v6cast_protocol::FrameRate::Fps60,
            audio: crate::prefs::AudioChoice::On,
            token: crate::token::Secret::generate(),
            name: "Alex".into(),
            port: 47600,
            encoder: v6cast_media::codec::BackendPreference::Auto,
        };
        let shared = Shared {
            kind: CaptureSource::Window,
            name: Some("A window with a rather long title that goes on and on".into()),
            size: Some(v6cast_media::Resolution::new(1280, 720)),
            border: true,
        };
        let audio = Some(AudioPlan::Silent(SilentReason::UnknownWindowOwner));
        Sharing::without_host(plan, shared, audio, 1)
    }

    /// The right edge of everything drawn.
    fn right_edge(out: &egui::FullOutput) -> f32 {
        out.shapes
            .iter()
            .map(|s| s.shape.visual_bounding_rect())
            .filter(|r| r.is_finite())
            .fold(0.0, |edge, r| edge.max(r.max.x))
    }

    #[test]
    fn the_share_screen_fits_the_window() {
        use crate::prefs::{AudioChoice, TokenMode};
        use crate::share::Phase;
        for lang in [Lang::En, Lang::Pt] {
            for live in [false, true] {
                let prefs = Prefs {
                    lang: Some(lang),
                    audio: AudioChoice::On,
                    token_mode: TokenMode::Fixed,
                    fixed_token: Some(crate::token::Secret::generate()),
                    ..Prefs::default()
                };
                let mut app = App::new(Store::in_memory(prefs), Lang::En, "alex".into(), quiet());
                app.show(Screen::Share);
                app.share.notice = Some(crate::share::ShareNotice::CaptureEnded);
                if live {
                    app.share.phase = Phase::Sharing(Box::new(offline_sharing()));
                }
                let edge = right_edge(&run(&mut app, 3));
                assert!(edge <= 1101.0, "{lang:?} live={live}: drawn up to x={edge}");
            }
        }
    }

    #[test]
    fn the_share_screen_draws_while_sharing() {
        use crate::share::Phase;
        for lang in [Lang::En, Lang::Pt] {
            let mut app = app(Some(lang), "alex");
            app.show(Screen::Share);
            app.share.phase = Phase::Sharing(Box::new(offline_sharing()));
            assert!(app.is_sharing());
            let out = run(&mut app, 2);
            assert!(!out.shapes.is_empty(), "{lang:?} drew nothing");
            app.share.stop();
            assert!(!app.is_sharing());
            assert_eq!(
                app.take_video_reset(),
                (false, true),
                "the preview is cleared"
            );
        }
    }

    /// Whether a widget named `label` was drawn.
    fn has_widget(out: &egui::FullOutput, label: &str) -> bool {
        out.platform_output
            .accesskit_update
            .as_ref()
            .expect("accessibility is on")
            .nodes
            .iter()
            .any(|(_, node)| node.label() == Some(label))
    }

    #[test]
    fn the_sidebar_folds_while_live_and_the_tab_brings_it_back() {
        use crate::share::Phase;
        let t = Lang::En.strings();
        let mut app = app(Some(Lang::En), "alex");
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        ctx.enable_accesskit();
        let out = frame(&ctx, &mut app, Vec::new());
        assert!(has_widget(&out, t.settings), "the sidebar shows");
        assert!(!has_widget(&out, t.show_list), "no tab while idle");

        app.share.phase = Phase::Sharing(Box::new(offline_sharing()));
        // An area shows from its second frame.
        frame(&ctx, &mut app, Vec::new());
        let out = frame(&ctx, &mut app, Vec::new());
        assert!(!has_widget(&out, t.settings), "folded while sharing");
        let tab = widget_at(&ctx, &out, t.show_list);
        frame(&ctx, &mut app, click(tab));
        let out = frame(&ctx, &mut app, Vec::new());
        assert!(has_widget(&out, t.settings), "the tab brings it back");
        let tab = widget_at(&ctx, &out, t.hide_list);
        frame(&ctx, &mut app, click(tab));
        frame(&ctx, &mut app, Vec::new());
        let out = frame(&ctx, &mut app, Vec::new());
        assert!(!has_widget(&out, t.settings), "and folds it again");

        app.show(Screen::Share);
        let out = frame(&ctx, &mut app, Vec::new());
        assert!(has_widget(&out, t.settings), "the sources stay");
        assert!(!has_widget(&out, t.show_list));

        app.show(Screen::Home);
        app.sidebar_open = true;
        app.share.stop();
        let out = frame(&ctx, &mut app, Vec::new());
        assert!(has_widget(&out, t.settings), "back when the share ends");
        app.share.phase = Phase::Sharing(Box::new(offline_sharing()));
        let out = frame(&ctx, &mut app, Vec::new());
        assert!(
            !has_widget(&out, t.settings),
            "folded again at the next share"
        );
    }

    fn invite(token: &str) -> crate::invite::Invite {
        crate::invite::Invite::new(
            "[2001:db8::5]:47600".parse().unwrap(),
            crate::token::Secret::new(token).unwrap(),
        )
    }

    #[test]
    fn the_recent_list_shows_remembered_hosts_and_forgets_them() {
        let t = Lang::En.strings();
        // No name to watch as: a click on a host stops at the form.
        let mut app = app(Some(Lang::En), "");
        app.recents
            .connected(&invite("Abcd-2345-Efgh-6789-Jkmn"), "Bruno", 0, true);
        app.recents
            .connected(&invite("Pqrs-2345-Tuvw-6789-Xyza"), "Carla", 0, true);
        app.recents
            .refused(&crate::token::Secret::new("Abcd-2345-Efgh-6789-Jkmn").unwrap());
        app.store_recents();
        assert_eq!(app.prefs().get().recent.len(), 1, "one entry, sealed");
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        ctx.enable_accesskit();
        let out = frame(&ctx, &mut app, Vec::new());
        assert!(has_widget(&out, "Carla"));

        let carla = widget_at(&ctx, &out, "Carla");
        frame(&ctx, &mut app, click(carla));
        assert_eq!(app.screen(), Screen::Watch, "a click watches the host");
        assert_eq!(app.watch.form.notice, Some(crate::watch::Notice::NameEmpty));

        frame(&ctx, &mut app, vec![egui::Event::PointerMoved(carla)]);
        let out = frame(&ctx, &mut app, vec![egui::Event::PointerMoved(carla)]);
        let forget = widget_at(&ctx, &out, t.recent_forget);
        frame(&ctx, &mut app, click(forget));
        assert!(app.recents.entries().is_empty(), "forgotten");
        assert!(app.prefs().get().recent.is_empty());
        let out = frame(&ctx, &mut app, Vec::new());
        assert!(!has_widget(&out, "Carla"));
    }

    #[test]
    fn the_form_remembers_only_when_ticked() {
        let t = Lang::En.strings();
        let mut app = app(Some(Lang::En), "alex");
        app.show(Screen::Watch);
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        ctx.enable_accesskit();
        let out = frame(&ctx, &mut app, Vec::new());
        assert!(!app.watch.form.remember, "off unless ticked");
        let tick = widget_at(&ctx, &out, t.remember_invite);
        frame(&ctx, &mut app, click(tick));
        assert!(app.watch.form.remember);
        frame(&ctx, &mut app, click(tick));
        assert!(!app.watch.form.remember);
    }

    #[test]
    fn an_expired_invite_stays_listed_but_does_not_connect() {
        let mut app = app(Some(Lang::En), "");
        let token = "Abcd-2345-Efgh-6789-Jkmn";
        app.recents.connected(&invite(token), "Bruno", 0, true);
        app.recents
            .refused(&crate::token::Secret::new(token).unwrap());
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        ctx.enable_accesskit();
        let out = frame(&ctx, &mut app, Vec::new());
        let bruno = widget_at(&ctx, &out, "Bruno");
        frame(&ctx, &mut app, click(bruno));
        assert_eq!(app.screen(), Screen::Home);
        assert!(app.watch.form.notice.is_none());
    }

    #[test]
    fn the_settings_clear_the_recent_list() {
        let t = Lang::En.strings();
        let mut app = app(Some(Lang::En), "alex");
        app.recents
            .connected(&invite("Abcd-2345-Efgh-6789-Jkmn"), "Bruno", 0, true);
        app.store_recents();
        app.open_settings();
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        ctx.enable_accesskit();
        frame(&ctx, &mut app, Vec::new());
        let out = frame(&ctx, &mut app, Vec::new());
        let clear = widget_at(&ctx, &out, t.clear_recent);
        frame(&ctx, &mut app, click(clear));
        assert!(app.recents.entries().is_empty());
        assert!(app.prefs().get().recent.is_empty());
    }

    #[test]
    fn an_empty_name_still_draws() {
        let mut app = app(None, "");
        let out = run(&mut app, 1);
        assert!(!out.shapes.is_empty());
    }
}
