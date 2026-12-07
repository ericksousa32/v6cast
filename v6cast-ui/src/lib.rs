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
//! The [`share`] screen shares a monitor or a window: it starts the capture
//! and the host session, shows a preview of what is sent, the invite and
//! the viewers.
//!
//! The `v6cast` program ([`shell::run`]) opens the window.

pub mod app;
pub mod i18n;
pub mod icons;
pub mod invite;
pub mod prefs;
pub mod share;
pub mod shell;
pub mod theme;
pub mod token;
pub mod video;
pub mod watch;
