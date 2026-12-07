//! v6cast-ui: the graphical application. One window with a navigation rail
//! (home, share, watch), a sidebar and the main area, drawn with egui on
//! wgpu; the text is in English or Portuguese.
//!
//! The `v6cast` program ([`shell::run`]) opens the window. Sharing and
//! watching from the window come in the next steps; until then the `host`
//! and `view` programs of `v6cast-runtime` do it.

pub mod app;
pub mod i18n;
pub mod icons;
pub mod shell;
pub mod theme;
