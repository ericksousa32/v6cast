//! v6cast-ui: the graphical application. One window with a navigation rail
//! (home, share, watch), a sidebar and the main area, drawn with egui on
//! wgpu; the text is in English or Portuguese.
//!
//! The user's choices are saved as they make them ([`prefs`]); a host gives
//! its viewers one [`invite`] line with its address and [`token`].
//!
//! The `v6cast` program ([`shell::run`]) opens the window. Sharing and
//! watching from the window come in the next steps; until then the `host`
//! and `view` programs of `v6cast-runtime` do it.

pub mod app;
pub mod i18n;
pub mod icons;
pub mod invite;
pub mod prefs;
pub mod shell;
pub mod theme;
pub mod token;
