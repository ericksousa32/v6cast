//! v6cast-ui: the graphical application. One window with a navigation rail
//! (home, share, watch), a sidebar and the main area, drawn with egui on
//! wgpu; the text is in English or Portuguese.
//!
//! The user's choices are saved as they make them ([`prefs`]); a host gives
//! its viewers one [`invite`] line with its address and [`token`].
//!
//! The [`watch`] screen connects to a host and shows its picture through
//! the [`video`] layer, under controls that hide when the mouse rests.
//!
//! Hosts the user chose to remember are listed in the sidebar, sealed in
//! the preferences file ([`recent`]).
//!
//! The [`share`] screen shares a monitor or a window: it starts the capture
//! and the host session, shows a preview of what is sent, the invite and
//! the viewers.
//!
//! The `v6cast` program ([`shell::run`]) opens the window.

pub mod app;
pub mod i18n;
pub mod icons;
pub mod invite;
pub mod logo;
pub mod prefs;
pub mod recent;
pub mod setup_preview;
pub mod share;
pub mod shell;
pub mod sounds;
pub mod theme;
pub mod token;
pub mod video;
pub mod watch;

/// Writes the system's own text of an error to the standard error: the
/// screen says what happened in the user's language, and this keeps the
/// detail for a bug report. Never pass a window title or a name here.
pub fn log_error(what: &str, error: &dyn std::fmt::Display) {
    eprintln!("v6cast: {what}: {error}");
}
